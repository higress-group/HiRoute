// ARGV[1] is the shared transport's stable operation identity. Each reservation
// is its own durable idempotency record; no sent/unknown/tombstone key gets TTL.
pub(super) const SCRIPT: &str = r#"
local action, policy = ARGV[2], ARGV[3]
local max_charge = 1000000000000
-- Already-sent reservations can settle independently of the remaining balance.
-- Match the management reader's aggregate bound for exact Lua integers.
local max_balance = 9007199254740991
local function typ(key, expected)
  local t = redis.call('TYPE',key).ok
  return t == 'none' or t == expected
end
if not typ(KEYS[1],'hash') or not typ(KEYS[2],'hash') or not typ(KEYS[3],'zset') or not typ(KEYS[4],'set') then return -1 end
local state = redis.call('HGET',KEYS[2],'state')
local t = redis.call('TIME')
local now = tonumber(t[1])*1000 + math.floor(tonumber(t[2])/1000)
-- An Unsent cancellation may overtake reserve. Persist closure before returning,
-- even if admission has not observed a management-provisioned account yet.
if action == 'unsent' and not state then
  redis.call('HSET',KEYS[2],'state','released','amount','0','settlement',ARGV[7],'closed_at_ms',now)
  redis.call('SADD',KEYS[4],KEYS[2])
  return 1
end
if (action == 'reserve' or action == 'sent') and redis.call('HGET',KEYS[1],'policy') ~= policy then return -1 end
if state and state ~= 'released' and redis.call('HGET',KEYS[2],'policy') ~= policy then return -1 end
local available = tonumber(redis.call('HGET',KEYS[1],'available'))
local occupied = tonumber(redis.call('HGET',KEYS[1],'occupied'))
local spent = tonumber(redis.call('HGET',KEYS[1],'spent'))
if not available or not occupied or not spent or available > max_charge or available < -max_balance
   or occupied < 0 or occupied > max_charge or spent < 0 or spent > max_balance then return -1 end
local function release(key, amount)
  redis.call('HINCRBY',KEYS[1],'available',amount)
  redis.call('HINCRBY',KEYS[1],'occupied',-amount)
  redis.call('HSET',key,'state','released','closed_at_ms',now)
  redis.call('ZREM',KEYS[3],key)
end
if action == 'reserve' then
  local free = ARGV[11] == '1' and ARGV[4] == '0'
  if state then
    if state == 'reserved' and redis.call('HGET',KEYS[2],'identity') == ARGV[6]
       and redis.call('HGET',KEYS[2],'estimate') == ARGV[5]
       and redis.call('HGET',KEYS[2],'amount') == ARGV[4]
       and redis.call('HGET',KEYS[2],'priced') == ARGV[11]
       and tonumber(redis.call('HGET',KEYS[2],'lease_until_ms') or '0') > now then return 2 end
    return -1
  end
  -- Preserve the admission envelope, including for zero-priced requests.
  if available < -max_charge or spent > 2 * max_charge
     or (not free and redis.call('HGET',KEYS[1],'reconciliation_required') == '1') then return -2 end
  if now >= tonumber(ARGV[10]) then return -1 end
  -- Bounded recovery of crashed, provably unsent reservations. A sent intent is
  -- removed from this deadline index atomically and is never reaped by time.
  local expired = redis.call('ZRANGEBYSCORE',KEYS[3],'-inf',now,'LIMIT',0,32)
  for _,key in ipairs(expired) do
    if not typ(key,'hash') then return -1 end
    if redis.call('HGET',key,'state') == 'reserved' then
      local amount = tonumber(redis.call('HGET',key,'amount'))
      if not amount or amount < 0 or amount > occupied then return -1 end
      release(key,amount)
      occupied = occupied - amount
      available = available + amount
    else redis.call('ZREM',KEYS[3],key) end
  end
  local amount = tonumber(ARGV[4])
  if not amount or amount < 0 or amount > max_charge then return -1 end
  if not free and ((ARGV[11] == '0' and available <= 0) or amount > available) then return -2 end
  local until_ms = math.min(now + tonumber(ARGV[9]),tonumber(ARGV[10]))
  redis.call('HINCRBY',KEYS[1],'available',-amount)
  redis.call('HINCRBY',KEYS[1],'occupied',amount)
  redis.call('HSET',KEYS[2],'state','reserved','amount',ARGV[4],'estimate',ARGV[5],
      'identity',ARGV[6],'request_id',ARGV[12],'priced',ARGV[11],'policy',policy,'created_at_ms',now,'lease_until_ms',until_ms)
  redis.call('ZADD',KEYS[3],until_ms,KEYS[2])
  redis.call('SADD',KEYS[4],KEYS[2])
  return 1
end
if not state then return -1 end
local amount = tonumber(redis.call('HGET',KEYS[2],'amount'))
if not amount or amount < 0 or amount > occupied then
  if state == 'released' and action == 'unsent' then return 2 end
  if state == 'settled' and action == 'usage' and redis.call('HGET',KEYS[2],'settlement') == ARGV[7] then return 2 end
  return -1
end
if action == 'sent' then
  if now >= tonumber(ARGV[10]) then return -1 end
  if state == 'sent' or state == 'unknown' then return 2 end
  if state ~= 'reserved' or now >= tonumber(ARGV[10]) then return -1 end
  if tonumber(redis.call('HGET',KEYS[2],'lease_until_ms') or '0') <= now then
    release(KEYS[2],amount)
    return -1
  end
  redis.call('HSET',KEYS[2],'state','sent','sent_at_ms',now)
  redis.call('ZREM',KEYS[3],KEYS[2])
  return 1
end
if action == 'unsent' then
  if state == 'released' then return 2 end
  if (state ~= 'reserved' and state ~= 'sent')
     or redis.call('HEXISTS',KEYS[2],'known_charge_micros') == 1 then return -1 end
  release(KEYS[2],amount)
  redis.call('HSET',KEYS[2],'settlement',ARGV[7])
  return 1
end
if action == 'unknown' then
  if state ~= 'sent' and state ~= 'unknown' then return -1 end
  if redis.call('HEXISTS',KEYS[2],'known_charge_micros') == 1 then return 2 end
  redis.call('HSET',KEYS[2],'state','unknown','settlement',ARGV[7])
  redis.call('ZREM',KEYS[3],KEYS[2])
  return 1
end
local function retain_overrun()
  -- Preserve the exact charge and conservative occupancy for reconciliation.
  redis.call('HSET',KEYS[1],'reconciliation_required','1')
  redis.call('HSET',KEYS[2],'state','unknown','settlement',ARGV[7],'known_charge_micros',ARGV[8])
  redis.call('ZREM',KEYS[3],KEYS[2])
  return 1
end
if action == 'usage' or action == 'overrun' then
  local known_charge = redis.call('HGET',KEYS[2],'known_charge_micros')
  if known_charge then
    if known_charge == ARGV[8] and redis.call('HGET',KEYS[2],'settlement') == ARGV[7] then return 2 end
    return -1
  end
  if state == 'settled' then
    if action == 'usage' and redis.call('HGET',KEYS[2],'settlement') == ARGV[7] then return 2 end
    return -1
  end
  if state ~= 'sent' and state ~= 'unknown' then return -1 end
  if action == 'overrun' then return retain_overrun() end
  local charge = tonumber(ARGV[8])
  if not charge or charge < 0 or charge > max_charge then return -1 end
  if spent > max_balance - charge or available < -max_balance + charge - amount then
    return retain_overrun()
  end
  redis.call('HINCRBY',KEYS[1],'available',amount-charge)
  redis.call('HINCRBY',KEYS[1],'occupied',-amount)
  redis.call('HINCRBY',KEYS[1],'spent',charge)
  redis.call('HSET',KEYS[2],'state','settled','settlement',ARGV[7],'charged_micros',ARGV[8],'closed_at_ms',now)
  redis.call('ZREM',KEYS[3],KEYS[2])
  return 1
end
return -1
"#;
