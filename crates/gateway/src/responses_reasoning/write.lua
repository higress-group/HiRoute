-- Four-tuple CAS. The op cache returns the original committed outcome.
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
local op_field = '_op:' .. ARGV[1]
local committed = redis.call('HGET', KEYS[1], op_field)
if committed then return cjson.decode(committed) end
local epoch = redis.call('HGET', KEYS[1], '_epoch')
local revision = tonumber(redis.call('HGET', KEYS[1], '_revision') or '0')
if (epoch and epoch ~= ARGV[4]) or revision ~= tonumber(ARGV[5]) then return -2 end
if not epoch and tonumber(ARGV[5]) ~= 0 then return -2 end
local clock = redis.call('TIME')
local now = tonumber(clock[1]) * 1000 + math.floor(tonumber(clock[2]) / 1000)
local expired = redis.call('ZRANGEBYSCORE', KEYS[6], '-inf', now - tonumber(ARGV[2]), 'LIMIT', 0, 128)
for _, fingerprint in ipairs(expired) do
    redis.call('HDEL', KEYS[1], fingerprint)
    redis.call('ZREM', KEYS[2], fingerprint)
    redis.call('ZREM', KEYS[6], fingerprint)
end
local result = {}
for i = 7, #ARGV do
    if redis.call('HGET', KEYS[1], '_prepared:' .. ARGV[i]) == ARGV[1] then
        redis.call('HDEL', KEYS[1], '_prepared:' .. ARGV[i])
        redis.call('ZREM', KEYS[7], ARGV[i])
    end
    local touched = redis.call('ZSCORE', KEYS[6], ARGV[i])
    local previous = false
    if touched and tonumber(touched) + tonumber(ARGV[2]) > now then
        previous = redis.call('HGET', KEYS[1], ARGV[i])
    end
    local value = ARGV[6]
    if previous and previous ~= value then value = '?' end
    redis.call('HSET', KEYS[1], ARGV[i], value)
    local sequence = redis.call('HINCRBY', KEYS[1], '_clock', 1)
    redis.call('ZADD', KEYS[2], sequence, ARGV[i])
    redis.call('ZADD', KEYS[6], now, ARGV[i])
    result[#result + 1] = value
end
local excess = redis.call('ZCARD', KEYS[2]) - tonumber(ARGV[3])
if excess > 0 then
    local oldest = redis.call('ZRANGE', KEYS[2], 0, excess - 1)
    for _, fingerprint in ipairs(oldest) do
        redis.call('HDEL', KEYS[1], fingerprint)
        redis.call('ZREM', KEYS[2], fingerprint)
        redis.call('ZREM', KEYS[6], fingerprint)
    end
end
revision = revision + 1
redis.call('HSET', KEYS[1], '_epoch', ARGV[4], '_revision', revision)
local outcome = {ARGV[4], revision, result}
redis.call('HSET', KEYS[1], op_field, cjson.encode(outcome))
redis.call('ZADD', KEYS[5], revision, op_field)
local old_ops = redis.call('ZRANGE', KEYS[5], 0, -65)
for _, operation in ipairs(old_ops) do
    redis.call('HDEL', KEYS[1], operation)
    redis.call('ZREM', KEYS[5], operation)
end
redis.call('SADD', KEYS[3], KEYS[1], KEYS[2], KEYS[5], KEYS[6], KEYS[7])
for _, index in ipairs({1, 2, 5, 6, 7}) do redis.call('PEXPIRE', KEYS[index], ARGV[2]) end
-- Other Store families may retain members for longer than reasoning's idle TTL.
if redis.call('PTTL', KEYS[3]) < tonumber(ARGV[2]) then
    redis.call('PEXPIRE', KEYS[3], ARGV[2])
end
return outcome
