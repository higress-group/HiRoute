-- ARGV[1] is the shared transport operation identity. Durable PG authority
-- decides whether this invocation may create. Every existing ledger is read-only.
local policy, opening, expires, create, grant = ARGV[2], ARGV[3], ARGV[4], ARGV[5], ARGV[6]
local schema = 'hiroute.management-quota-provision/v1'
local function typ(key)
  return redis.call('TYPE',key).ok
end
local function integer(value, low, high)
  if not value or not string.match(value,'^%-?%d+$') then return nil end
  if value == '-0' or string.match(value,'^%-?0%d') then return nil end
  local number = tonumber(value)
  if not number or number < low or number > high then return nil end
  return number
end
local opening_number = integer(opening,0,1000000000000)
local expiry_number = integer(expires,1,9007199254740991)
local function digest(value)
  return value and #value == 71 and string.match(value,'^sha256:[0-9a-f]+$')
end
if not opening_number or not expiry_number or not digest(policy) or not digest(grant)
   or (create ~= '0' and create ~= '1') then return -1 end
local now = redis.call('TIME')
local now_ms = tonumber(now[1])*1000 + math.floor(tonumber(now[2])/1000)
if now_ms >= expiry_number then return -1 end
local account, pending, reservations = typ(KEYS[1]),typ(KEYS[2]),typ(KEYS[3])
if (pending ~= 'none' and pending ~= 'zset')
   or (reservations ~= 'none' and reservations ~= 'set') then return -1 end
if account == 'none' then
  -- Orphan indexes can contain Unknown or closed-operation evidence.
  if create ~= '1' then return -2 end
  if pending ~= 'none' or reservations ~= 'none' then return -1 end
  redis.call('HSET',KEYS[1],'policy',policy,'available',opening,'occupied','0',
      'spent','0','provision_schema',schema,'opening_micros',opening,'grant_digest',grant)
  return 1
end
if account ~= 'hash' or redis.call('PTTL',KEYS[1]) ~= -1 then return -1 end
if (pending ~= 'none' and redis.call('PTTL',KEYS[2]) ~= -1)
   or (reservations ~= 'none' and redis.call('PTTL',KEYS[3]) ~= -1) then return -1 end
if redis.call('HGET',KEYS[1],'policy') ~= policy then return -3 end
if redis.call('HGET',KEYS[1],'grant_digest') ~= grant then return -4 end
if redis.call('HGET',KEYS[1],'provision_schema') ~= schema
   or redis.call('HGET',KEYS[1],'opening_micros') ~= opening then return -1 end
local available = integer(redis.call('HGET',KEYS[1],'available'),-1000000000000,1000000000000)
local occupied = integer(redis.call('HGET',KEYS[1],'occupied'),0,1000000000000)
local spent = integer(redis.call('HGET',KEYS[1],'spent'),0,2000000000000)
if not available or not occupied or not spent
   or available + occupied + spent ~= opening_number then return -1 end
local reconciliation = redis.call('HGET',KEYS[1],'reconciliation_required')
if reconciliation and reconciliation ~= '1' then return -1 end
if reservations == 'none' and (pending ~= 'none' or occupied > 0 or spent > 0 or reconciliation)
   then return -1 end
return 2
