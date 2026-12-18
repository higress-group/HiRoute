-- A prepared marker carries no source evidence and cannot project a request.
if redis.call('EXISTS', KEYS[4]) == 1 then return -1 end
-- A valid member must remain discoverable by the common session deletion index.
local index_type = redis.call('TYPE', KEYS[3]).ok
if index_type ~= 'none' and index_type ~= 'set' then return -4 end
local expected = {'hash', 'zset', 'set', false, 'zset', 'zset', 'zset'}
for _, index in ipairs({1, 2, 5, 6, 7}) do
    local kind = redis.call('TYPE', KEYS[index]).ok
    if kind ~= 'none' and (kind ~= expected[index] or index_type ~= 'set'
        or redis.call('SISMEMBER', KEYS[3], KEYS[index]) ~= 1) then return -4 end
end
local epoch = redis.call('HGET', KEYS[1], '_epoch')
local revision = tonumber(redis.call('HGET', KEYS[1], '_revision') or '0')
if (epoch and epoch ~= ARGV[2]) or revision ~= tonumber(ARGV[3]) then return -2 end
local clock = redis.call('TIME')
local now = tonumber(clock[1]) * 1000 + math.floor(tonumber(clock[2]) / 1000)
local expired = redis.call('ZRANGEBYSCORE', KEYS[7], '-inf', now, 'LIMIT', 0, 128)
for _, fingerprint in ipairs(expired) do
    redis.call('HDEL', KEYS[1], '_prepared:' .. fingerprint)
    redis.call('ZREM', KEYS[7], fingerprint)
end
if redis.call('ZCARD', KEYS[7]) + #ARGV - 5 > tonumber(ARGV[5]) then return -3 end
redis.call('HSET', KEYS[1], '_epoch', ARGV[2], '_revision', revision)
for i = 6, #ARGV do
    redis.call('HSET', KEYS[1], '_prepared:' .. ARGV[i], ARGV[1])
    redis.call('ZADD', KEYS[7], now + 250, ARGV[i])
end
redis.call('SADD', KEYS[3], KEYS[1], KEYS[7])
for _, index in ipairs({1, 7}) do redis.call('PEXPIRE', KEYS[index], ARGV[4]) end
if redis.call('PTTL', KEYS[3]) < tonumber(ARGV[4]) then
    redis.call('PEXPIRE', KEYS[3], ARGV[4])
end
return 1
