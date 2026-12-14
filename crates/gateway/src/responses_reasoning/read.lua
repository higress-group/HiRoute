-- Previous HMAC generations are strictly read-only, including TTL and LRU.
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
local clock = redis.call('TIME')
local now = tonumber(clock[1]) * 1000 + math.floor(tonumber(clock[2]) / 1000)
local writable = ARGV[4] == '1'
if writable then
    local expired = redis.call('ZRANGEBYSCORE', KEYS[6], '-inf', now - tonumber(ARGV[2]), 'LIMIT', 0, 128)
    for _, fingerprint in ipairs(expired) do
        redis.call('HDEL', KEYS[1], fingerprint)
        redis.call('ZREM', KEYS[2], fingerprint)
        redis.call('ZREM', KEYS[6], fingerprint)
    end
    local expired_prepared = redis.call('ZRANGEBYSCORE', KEYS[7], '-inf', now, 'LIMIT', 0, 128)
    for _, fingerprint in ipairs(expired_prepared) do
        redis.call('HDEL', KEYS[1], '_prepared:' .. fingerprint)
        redis.call('ZREM', KEYS[7], fingerprint)
    end
end
local result = {}
for i = 5, #ARGV do
    local touched = redis.call('ZSCORE', KEYS[6], ARGV[i])
    local value = false
    if touched and tonumber(touched) + tonumber(ARGV[2]) > now then
        value = redis.call('HGET', KEYS[1], ARGV[i])
        if value and writable then
            local sequence = redis.call('HINCRBY', KEYS[1], '_clock', 1)
            redis.call('ZADD', KEYS[2], sequence, ARGV[i])
            redis.call('ZADD', KEYS[6], now, ARGV[i])
        end
    elseif writable then
        redis.call('HDEL', KEYS[1], ARGV[i])
        redis.call('ZREM', KEYS[2], ARGV[i])
        redis.call('ZREM', KEYS[6], ARGV[i])
    end
    local prepared_until = redis.call('ZSCORE', KEYS[7], ARGV[i])
    if prepared_until and tonumber(prepared_until) > now then value = '~' end
    result[#result + 1] = value or false
end
local epoch = redis.call('HGET', KEYS[1], '_epoch') or ''
local revision = tonumber(redis.call('HGET', KEYS[1], '_revision') or '0')
if epoch ~= '' and writable then
    for _, index in ipairs({1, 2, 5, 6, 7}) do redis.call('PEXPIRE', KEYS[index], ARGV[2]) end
    if redis.call('PTTL', KEYS[3]) < tonumber(ARGV[2]) then
        redis.call('PEXPIRE', KEYS[3], ARGV[2])
    end
end
return {epoch, revision, result}
