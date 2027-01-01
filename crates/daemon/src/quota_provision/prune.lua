-- Explicit retired-period pruning, with authority supplied by PostgreSQL.
-- No balance, pending reservation or unknown outcome is mutated here.
local policy, opening, expires, grant = ARGV[2],ARGV[3],ARGV[4],ARGV[5]
local retention, cursor, pending = ARGV[6],ARGV[7],cjson.decode(ARGV[8])
local function typ(key) return redis.call('TYPE',key).ok end
local function integer(value,low,high)
  if not value or not string.match(value,'^%-?%d+$') or value=='-0' or string.match(value,'^%-?0%d') then return nil end
  local n=tonumber(value)
  if not n or n<low or n>high then return nil end
  return n
end
local opening_number=integer(opening,0,1000000000000)
local expiry_number=integer(expires,1,9007199254740991)
local keep_ms=integer(retention,1,9007199254740991)
if not opening_number or not expiry_number or not keep_ms then return -1 end
local now=redis.call('TIME')
local now_ms=tonumber(now[1])*1000+math.floor(tonumber(now[2])/1000)
if now_ms<expiry_number then return -1 end
if typ(KEYS[1])=='none' then return -2 end
if typ(KEYS[1])~='hash' or redis.call('PTTL',KEYS[1])~=-1 then return -1 end
if redis.call('HGET',KEYS[1],'policy')~=policy then return -3 end
if redis.call('HGET',KEYS[1],'grant_digest')~=grant then return -4 end
if redis.call('HGET',KEYS[1],'provision_schema')~='hiroute.management-quota-provision/v1'
   or redis.call('HGET',KEYS[1],'opening_micros')~=opening then return -1 end
local available=integer(redis.call('HGET',KEYS[1],'available'),-1000000000000,1000000000000)
local occupied=integer(redis.call('HGET',KEYS[1],'occupied'),0,1000000000000)
local spent=integer(redis.call('HGET',KEYS[1],'spent'),0,2000000000000)
local reconciliation=redis.call('HGET',KEYS[1],'reconciliation_required')
if not available or not occupied or not spent or available+occupied+spent~=opening_number
   or (reconciliation and reconciliation~='1') then return -1 end
local pending_type,index_type=typ(KEYS[2]),typ(KEYS[3])
if (pending_type~='none' and pending_type~='zset') or (index_type~='none' and index_type~='set') then return -1 end
if (pending_type~='none' and redis.call('PTTL',KEYS[2])~=-1)
   or (index_type~='none' and redis.call('PTTL',KEYS[3])~=-1) then return -1 end
local preserve_evidence=pending_type~='none' or occupied>0 or reconciliation=='1'
if index_type=='none' and preserve_evidence then return -1 end
if #pending==0 then
  local page=redis.call('SSCAN',KEYS[3],cursor,'COUNT',32)
  cursor,pending=page[1],page[2]
  if #pending>4096 then return -1 end
  for i,key in ipairs(pending) do
    if string.sub(key,1,#KEYS[1]+1)~=KEYS[1]..':' then return -1 end
    pending[i]=string.sub(key,#KEYS[1]+2)
  end
end
local selected,remaining,seen={},{},{}
local inspected,retained=0,0
-- SSCAN COUNT is advisory. Carry every unprocessed tail member in the receipt.
for i,suffix in ipairs(pending) do
  local key=KEYS[1]..':'..suffix
  if i>32 then remaining[#remaining+1]=suffix
  elseif not seen[key] then
    seen[key]=true
    inspected=inspected+1
    local token=string.match(suffix,'^reservation:([0-9a-f]+)$')
    local imported=string.match(suffix,'^import%-hold:([0-9a-f]+)$')
    if (not token or #token~=64) and (not imported or #imported~=64) then return -1 end
    if imported then retained=retained+1
    elseif redis.call('SISMEMBER',KEYS[3],key)==0 then retained=retained+1
    elseif typ(key)~='hash' or redis.call('PTTL',key)~=-1 then return -1
    else
      local state=redis.call('HGET',key,'state')
      local closed=integer(redis.call('HGET',key,'closed_at_ms'),1,9007199254740991)
      -- Earlier Unsent tombstones lack a trustworthy completion time and stay.
      if (state~='settled' and state~='released') or not closed or closed>now_ms-keep_ms
         or redis.call('ZSCORE',KEYS[2],key) then retained=retained+1
      else
        local amount=integer(redis.call('HGET',key,'amount'),0,1000000000000)
        if not amount or (redis.call('HGET',key,'policy')~=policy and not (state=='released' and amount==0)) then return -1 end
        if not redis.acl_check_cmd('DEL',key) or not redis.acl_check_cmd('SREM',KEYS[3],key) then return -1 end
        selected[#selected+1]=key
      end
    end
  end
end
-- Validate the complete page before the first mutation. Keep one existing
-- reservation when unresolved occupancy or reconciliation still needs its index.
local members=redis.call('SCARD',KEYS[3])
local removed=0
for _,key in ipairs(selected) do
  if preserve_evidence and members<=1 then retained=retained+1
  else
    redis.call('SREM',KEYS[3],key)
    redis.call('DEL',key)
    removed=removed+1
    members=members-1
  end
end
return {cursor,remaining,inspected,removed,retained}
