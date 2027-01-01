-- Read-only admission metadata. Never initialize over corrupt or deleted state.
local function kind(key) return redis.call('TYPE',key).ok end
local function integer(value)
  return type(value)=='string' and #value>0 and #value<=20 and value:match('^%d+$')
    and (#value==1 or value:sub(1,1)~='0')
    and (#value<20 or value<='18446744073709551615')
end
local function hex(value,size)
  return type(value)=='string' and #value==size and value:match('^[0-9a-f]+$')
end
local function now()
  local t=redis.call('TIME'); return tonumber(t[1])*1000+math.floor(tonumber(t[2])/1000)
end
local time=now()
if #KEYS~=4 or #ARGV~=4 then return {'bad_input'} end
for i=1,4 do for j=i+1,4 do if KEYS[i]==KEYS[j] then return {'bad_input'} end end end
if #ARGV[1]==0 or #ARGV[2]==0 or #ARGV[3]==0 or not integer(ARGV[4]) or ARGV[4]=='0' then return {'bad_input'} end
if redis.call('EXISTS',KEYS[3])~=0 then return {'deleted'} end
local index=kind(KEYS[2])
if index~='none' and index~='set' then return {'corrupt_index'} end
local gap_kind=kind(KEYS[4]);if gap_kind~='none' and gap_kind~='string' then return {'corrupt_gap'} end
local gap=redis.call('GET',KEYS[4]) or ''
if gap_kind=='string' and (#gap==0 or #gap>192) then return {'corrupt_gap'} end
if gap_kind=='string' and (index~='set' or redis.call('SISMEMBER',KEYS[2],KEYS[4])~=1) then return {'corrupt_index'} end
local state=kind(KEYS[1])
if state=='none' then return {'missing',string.format('%.0f',time),gap} end
if state~='string' then return {'corrupt'} end
local ok,cell=pcall(cjson.decode,redis.call('GET',KEYS[1]))
if not ok or type(cell)~='table' or cell.schema_version~='hiroute.gateway.agent-history-cell/v1'
  or type(cell.payload)~='string' or not hex(cell.sha256,64)
  or not hex(cell.state_epoch,32) or not integer(cell.revision) or cell.revision=='0'
  or type(cell.captured_at_ms)~='number' or cell.captured_at_ms<0
  or cell.captured_at_ms>time or cell.captured_at_ms~=math.floor(cell.captured_at_ms) then return {'corrupt'} end
if cell.workspace~=ARGV[2] or cell.control_epoch~=ARGV[3] or cell.key_epoch~=ARGV[4] then return {'identity'} end
if redis.call('SISMEMBER',KEYS[2],KEYS[1])~=1 then return {'corrupt_index'} end
local ttl=redis.call('PTTL',KEYS[1]);if ttl<=0 then return {'expired'} end
return {'loaded',cell.state_epoch,cell.revision,cell.payload,cell.sha256,
  string.format('%.0f',time),string.format('%.0f',cell.captured_at_ms),tostring(ttl),gap}
