-- One bounded sibling candidate; no accepted state or delivery proof is changed.
-- KEYS: state,index,barrier,gap,prepared. ARGV: original op_id, identity,
-- state_epoch,base_revision,branch,request,payload,sha256,ttl,deadline,gap_token.
local function kind(key) return redis.call('TYPE',key).ok end
local function integer(value)
  return type(value)=='string' and #value>0 and #value<=20 and value:match('^%d+$')
    and (#value==1 or value:sub(1,1)~='0')
    and (#value<20 or value<='18446744073709551615')
end
local function hex(value,size)
  return type(value)=='string' and #value==size and value:match('^[0-9a-f]+$')
end
local function less(a,b) return #a<#b or (#a==#b and a<b) end
if #KEYS~=5 or #ARGV~=13 then return {'bad_input'} end
for i=1,5 do for j=i+1,5 do if KEYS[i]==KEYS[j] then return {'bad_input'} end end end
local op,workspace,control,key_epoch,epoch,base,branch,request,payload,hash,ttl,deadline,gap_token=unpack(ARGV)
if #op==0 or #op>192 or #workspace==0 or #control==0
  or not integer(key_epoch) or key_epoch=='0' or not hex(epoch,32) or not integer(base)
  or #branch==0 or #branch>256 or #request==0 or #request>256 or not hex(hash,64)
  or not integer(ttl) or not integer(deadline) or #gap_token>192 then return {'bad_input'} end
local ttl_ms=tonumber(ttl);local deadline_ms=tonumber(deadline)
if ttl_ms<=0 or ttl_ms>3600000 or deadline_ms>9007199254740991 then return {'bad_input'} end
if redis.call('EXISTS',KEYS[3])~=0 then return {'deleted'} end
local index=kind(KEYS[2]);if index~='none' and index~='set' then return {'corrupt_index'} end
local gap_kind=kind(KEYS[4]);if gap_kind~='none' and gap_kind~='string' then return {'corrupt_gap'} end
local gap=redis.call('GET',KEYS[4]) or ''
if gap_kind=='string' and (#gap==0 or #gap>192) then return {'corrupt_gap'} end
if gap_kind=='string' and (index~='set' or redis.call('SISMEMBER',KEYS[2],KEYS[4])~=1) then return {'corrupt_index'} end
if gap~=gap_token then return {'gap_conflict'} end
local state=kind(KEYS[1])
if state=='none' then
  if base~='0' then return {'missing'} end
elseif state=='string' then
  if index~='set' or redis.call('SISMEMBER',KEYS[2],KEYS[1])~=1 then return {'corrupt_index'} end
  local ok,cell=pcall(cjson.decode,redis.call('GET',KEYS[1]))
  if not ok or type(cell)~='table' or cell.schema_version~='hiroute.gateway.agent-history-cell/v1'
    or not hex(cell.state_epoch,32) or not integer(cell.revision) or cell.revision=='0'
    or type(cell.payload)~='string' or not hex(cell.sha256,64) then return {'corrupt'} end
  if cell.workspace~=workspace or cell.control_epoch~=control or cell.key_epoch~=key_epoch then return {'identity'} end
  if cell.state_epoch~=epoch or cell.revision~=base then return {'conflict'} end
else return {'corrupt'} end
local candidate=kind(KEYS[5])
if candidate=='string' then
  if index~='set' or redis.call('SISMEMBER',KEYS[2],KEYS[5])~=1 then return {'corrupt_index'} end
  local ok,prior=pcall(cjson.decode,redis.call('GET',KEYS[5]))
  if not ok or type(prior)~='table' or prior.schema_version~='hiroute.gateway.agent-history-prepared-cell/v1'
    or (prior.phase~='prepared' and prior.phase~='delivered') or not hex(prior.state_epoch,32) or not integer(prior.base_revision)
    or type(prior.op_id)~='string' or #prior.op_id==0 or #prior.op_id>192
    or type(prior.request_id)~='string' or #prior.request_id==0 or #prior.request_id>256
    or type(prior.branch_id)~='string' or #prior.branch_id==0 or #prior.branch_id>256
    or type(prior.payload)~='string' or not hex(prior.sha256,64)
    or type(prior.gap_token)~='string' or #prior.gap_token>192
    or not integer(prior.ttl_ms) or not integer(prior.deadline_ms) then return {'corrupt'} end
  if prior.workspace~=workspace or prior.control_epoch~=control or prior.key_epoch~=key_epoch then return {'identity'} end
  if prior.op_id==op then
    if prior.state_epoch~=epoch or prior.base_revision~=base or prior.branch_id~=branch
      or prior.request_id~=request or prior.sha256~=hash or prior.gap_token~=gap_token
      or prior.ttl_ms~=ttl or prior.deadline_ms~=deadline then return {'op_conflict'} end
    return {'prepared',epoch,base}
  end
  if prior.state_epoch==epoch then
    if not less(prior.base_revision,base) then return {'conflict'} end
  elseif state=='none' then return {'conflict'} end
elseif candidate~='none' then return {'corrupt'} end
local clock=redis.call('TIME');local now=tonumber(clock[1])*1000+math.floor(tonumber(clock[2])/1000)
if now>=deadline_ms or deadline_ms-now>ttl_ms then return {'expired'} end
local cell={schema_version='hiroute.gateway.agent-history-prepared-cell/v1',phase='prepared',
  workspace=workspace,control_epoch=control,key_epoch=key_epoch,state_epoch=epoch,base_revision=base,
  branch_id=branch,request_id=request,op_id=op,payload=payload,sha256=hash,gap_token=gap_token,
  ttl_ms=ttl,deadline_ms=deadline,written_at_ms=now}
local encoded=cjson.encode(cell)
redis.call('SADD',KEYS[2],KEYS[5])
local index_ttl=redis.call('PTTL',KEYS[2]);if index_ttl<ttl_ms*2 then redis.call('PEXPIRE',KEYS[2],ttl_ms*2) end
redis.call('SET',KEYS[5],encoded,'PX',ttl_ms)
return {'prepared',epoch,base}
