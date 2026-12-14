-- A payload-free fence for an execution omitted by optional history admission.
-- KEYS: state, session index, deletion barrier, per-state gap. ARGV: op_id, TTL ms.
local function kind(key) return redis.call('TYPE',key).ok end
if #KEYS~=4 or #ARGV~=2 then return {'bad_input'} end
for i=1,4 do for j=i+1,4 do if KEYS[i]==KEYS[j] then return {'bad_input'} end end end
local op,ttl=unpack(ARGV)
if #op==0 or #op>192 or #ttl==0 or #ttl>10 or not ttl:match('^%d+$')
  or (#ttl>1 and ttl:sub(1,1)=='0') then return {'bad_input'} end
ttl=tonumber(ttl);if ttl<=0 or ttl>2147483647 then return {'bad_input'} end
if redis.call('EXISTS',KEYS[3])~=0 then return {'deleted'} end
local index=kind(KEYS[2]);if index~='none' and index~='set' then return {'corrupt_index'} end
local state=kind(KEYS[1]);if state~='none' and state~='string' then return {'corrupt'} end
if state=='string' and (index~='set' or redis.call('SISMEMBER',KEYS[2],KEYS[1])~=1) then return {'corrupt_index'} end
local gap=kind(KEYS[4]);if gap~='none' and gap~='string' then return {'corrupt_gap'} end
if gap=='string' then
  local token=redis.call('GET',KEYS[4])
  if #token==0 or #token>192 then return {'corrupt_gap'} end
  if index~='set' or redis.call('SISMEMBER',KEYS[2],KEYS[4])~=1 then return {'corrupt_index'} end
end
redis.call('SADD',KEYS[2],KEYS[4])
local index_ttl=redis.call('PTTL',KEYS[2]);if index_ttl<ttl*2 then redis.call('PEXPIRE',KEYS[2],ttl*2) end
redis.call('SET',KEYS[4],op,'PX',ttl)
return {'marked',op}
