-- Stopped-source opening only. All keys and rows are validated before mutation.
-- Existing accounts are verified byte-for-byte; this script never resets them.
local function typ(key) return redis.call('TYPE',key).ok end
local function number(value,lo,hi)
  if type(value)~='string' or not string.match(value,'^%-?%d+$')
     or value=='-0' or string.match(value,'^%-?0%d') then return nil end
  local n=tonumber(value)
  if not n or n<lo or n>hi then return nil end
  return n
end
local function digest(value)
  return value and #value==71 and string.match(value,'^sha256:[0-9a-f]+$')
end
local policy,opening,expires,create,grant=ARGV[2],ARGV[3],ARGV[4],ARGV[5],ARGV[6]
local proof,available,occupied,spent=ARGV[7],ARGV[8],ARGV[9],ARGV[10]
local lifetime,renewal,source,manifest=ARGV[11],ARGV[12],ARGV[13],ARGV[14]
local a,o,s=number(available,-1000000000000,1000000000000),number(occupied,0,1000000000000),number(spent,0,2000000000000)
local total=number(opening,0,1000000000000)
local expiry=number(expires,1,9007199254740991)
if not a or not o or not s or not total or a+o+s~=total or not expiry
   or not digest(policy) or not digest(grant) or not digest(proof) or not digest(manifest)
   or (create~='0' and create~='1') then return -1 end
local decoded,holds=pcall(cjson.decode,ARGV[15])
if not decoded or type(holds)~='table' or #KEYS~=#holds+3 then return -1 end
local now=redis.call('TIME')
if tonumber(now[1])*1000+math.floor(tonumber(now[2])/1000)>=expiry then return -1 end
local account,index,pending=typ(KEYS[1]),typ(KEYS[3]),typ(KEYS[2])
if pending~='none' or (index~='none' and index~='set') then return -1 end
local creating=account=='none'
if creating then
  if create~='1' then return -2 end
  if index~='none' then return -1 end
elseif account~='hash' or redis.call('PTTL',KEYS[1])~=-1 then return -1 end
local held=0
for i,h in ipairs(holds) do
  if type(h.token)~='string' or #h.token~=64 or not string.match(h.token,'^[0-9a-f]+$')
     or KEYS[i+3]~=KEYS[1]..':import-hold:'..h.token
     or type(h.reservation_id)~='string' or type(h.source_budget_epoch)~='string'
     or (h.source_state~='reserved' and h.source_state~='sent' and h.source_state~='pending')
     or type(h.current_period)~='boolean' then return -1 end
  local amount=number(h.amount_micros,0,1000000000000)
  if not amount then return -1 end
  if h.current_period then held=held+amount end
  if held>o then return -1 end
  local key=KEYS[i+3]
  if creating then
    if typ(key)~='none' then return -1 end
  elseif typ(key)~='hash' or redis.call('PTTL',key)~=-1
     or redis.call('SISMEMBER',KEYS[3],key)~=1
     or redis.call('HGET',key,'state')~='unknown'
     or redis.call('HGET',key,'amount')~=h.amount_micros
     or redis.call('HGET',key,'policy')~=policy
     or redis.call('HGET',key,'source')~=source
     or redis.call('HGET',key,'reservation_id')~=h.reservation_id
     or redis.call('HGET',key,'source_budget_epoch')~=h.source_budget_epoch
     or redis.call('HGET',key,'source_state')~=h.source_state
     or redis.call('HGET',key,'current_period')~=(h.current_period and '1' or '0') then return -1 end
end
if held~=o then return -1 end
if not creating then
  if redis.call('HGET',KEYS[1],'policy')~=policy then return -3 end
  if redis.call('HGET',KEYS[1],'grant_digest')~=grant then return -4 end
  if redis.call('HGET',KEYS[1],'provision_schema')~='hiroute.offline-quota-opening/v1'
     or redis.call('HGET',KEYS[1],'opening_digest')~=proof
     or redis.call('HGET',KEYS[1],'opening_micros')~=opening
     or redis.call('HGET',KEYS[1],'available')~=available
     or redis.call('HGET',KEYS[1],'occupied')~=occupied
     or redis.call('HGET',KEYS[1],'spent')~=spent
     or redis.call('HGET',KEYS[1],'lifetime_spent_micros')~=lifetime
     or redis.call('HGET',KEYS[1],'renewal_index')~=renewal
     or redis.call('HGET',KEYS[1],'source')~=source
     or redis.call('HGET',KEYS[1],'manifest_digest')~=manifest
     or redis.call('HEXISTS',KEYS[1],'reconciliation_required')~=0 then return -1 end
  if index=='set' and (redis.call('PTTL',KEYS[3])~=-1 or redis.call('SCARD',KEYS[3])~=#holds) then return -1 end
  return 2
end
redis.call('HSET',KEYS[1],'policy',policy,'available',available,'occupied',occupied,'spent',spent,
  'grant_digest',grant,'provision_schema','hiroute.offline-quota-opening/v1','opening_digest',proof,
  'opening_micros',opening,'lifetime_spent_micros',lifetime,'renewal_index',renewal,'source',source,'manifest_digest',manifest)
for i,h in ipairs(holds) do
  redis.call('HSET',KEYS[i+3],'state','unknown','amount',h.amount_micros,'policy',policy,
    'source',source,'reservation_id',h.reservation_id,'source_budget_epoch',h.source_budget_epoch,
    'source_state',h.source_state,'current_period',h.current_period and '1' or '0')
  redis.call('SADD',KEYS[3],KEYS[i+3])
end
return 1
