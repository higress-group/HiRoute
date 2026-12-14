-- Promote only the exact prepared candidate. The immutable candidate payload,
-- its digest and remaining TTL are preserved; no main history state is written.
-- KEYS: main,index,barrier,gap,prepared. ARGV: promotion_op,workspace,control,
-- key_epoch,state_epoch,base_revision,branch,request,prepared_op,sha256,gap,boundary.
local function kind(key) return redis.call('TYPE',key).ok end
local function integer(value)
  return type(value)=='string' and #value>0 and #value<=20 and value:match('^%d+$')
    and (#value==1 or value:sub(1,1)~='0')
    and (#value<20 or value<='18446744073709551615')
end
local function hex(value,size)
  return type(value)=='string' and #value==size and value:match('^[0-9a-f]+$')
end
local function increment(value)
  if value=='18446744073709551615' then return nil end
  local result='';local carry=1
  for i=#value,1,-1 do
    local n=tonumber(value:sub(i,i))+carry
    if n==10 then n=0;carry=1 else carry=0 end
    result=tostring(n)..result
  end
  if carry==1 then result='1'..result end
  return result
end
local function boundary(value)
  return value=='http1_chunked_terminal' or value=='http1_content_length' or value=='http2_end_stream'
end
if #KEYS~=5 or #ARGV~=12 then return {'bad_input'} end
for i=1,5 do for j=i+1,5 do if KEYS[i]==KEYS[j] then return {'bad_input'} end end end
local op,workspace,control,key_epoch,epoch,base,branch,request,prepared_op,hash,expected_gap,protocol=unpack(ARGV)
if #op==0 or #op>192 or #workspace==0 or #control==0 or not integer(key_epoch) or key_epoch=='0'
  or not hex(epoch,32) or not integer(base) or #branch==0 or #branch>256 or #request==0 or #request>256
  or #prepared_op==0 or #prepared_op>192 or not hex(hash,64) or #expected_gap>192
  or not boundary(protocol) or op~='delivered:'..prepared_op then return {'bad_input'} end
if redis.call('EXISTS',KEYS[3])~=0 then return {'deleted'} end
local index=kind(KEYS[2]);if index~='none' and index~='set' then return {'corrupt_index'} end
local gap_kind=kind(KEYS[4]);if gap_kind~='none' and gap_kind~='string' then return {'corrupt_gap'} end
local gap=redis.call('GET',KEYS[4]) or ''
if gap_kind=='string' and (#gap==0 or #gap>192) then return {'corrupt_gap'} end
if gap_kind=='string' and (index~='set' or redis.call('SISMEMBER',KEYS[2],KEYS[4])~=1) then return {'corrupt_index'} end
if gap~='' and gap~=expected_gap then return {'gap_conflict'} end
local advanced=false;local main
local state=kind(KEYS[1])
if state=='none' then
  if base~='0' then return {'missing'} end
elseif state=='string' then
  if index~='set' or redis.call('SISMEMBER',KEYS[2],KEYS[1])~=1 then return {'corrupt_index'} end
  local ok;ok,main=pcall(cjson.decode,redis.call('GET',KEYS[1]))
  if not ok or type(main)~='table' or main.schema_version~='hiroute.gateway.agent-history-cell/v1'
    or not hex(main.state_epoch,32) or not integer(main.revision) or main.revision=='0'
    or type(main.payload)~='string' or not hex(main.sha256,64) then return {'corrupt'} end
  if main.workspace~=workspace or main.control_epoch~=control or main.key_epoch~=key_epoch then return {'identity'} end
  if main.state_epoch~=epoch then return {'conflict'} end
  advanced=main.revision==increment(base)
  if main.revision~=base and not advanced then return {'conflict'} end
else return {'corrupt'} end
if gap=='' and expected_gap~='' then
  -- Only a matching main-state CAS may explain consumption of this gap marker.
  -- Natural gap expiry while the main tuple is unchanged never upgrades evidence.
  if not advanced or type(main.ops)~='table' then return {'gap_conflict'} end
  local last=main.ops[#main.ops]
  if type(last)~='table' or last.base~=base or last.revision~=main.revision
    or last.branch_id~=branch or last.gap_token~=expected_gap then return {'gap_conflict'} end
end
local candidate=kind(KEYS[5])
if candidate=='none' then return {'missing'} end
if candidate~='string' then return {'corrupt'} end
if index~='set' or redis.call('SISMEMBER',KEYS[2],KEYS[5])~=1 then return {'corrupt_index'} end
local ok,cell=pcall(cjson.decode,redis.call('GET',KEYS[5]))
if not ok or type(cell)~='table' or cell.schema_version~='hiroute.gateway.agent-history-prepared-cell/v1'
  or (cell.phase~='prepared' and cell.phase~='delivered') or not hex(cell.state_epoch,32)
  or not integer(cell.base_revision) or type(cell.branch_id)~='string' or #cell.branch_id==0 or #cell.branch_id>256
  or type(cell.request_id)~='string' or #cell.request_id==0 or #cell.request_id>256
  or type(cell.op_id)~='string' or #cell.op_id==0 or #cell.op_id>192
  or type(cell.payload)~='string' or not hex(cell.sha256,64)
  or type(cell.gap_token)~='string' or #cell.gap_token>192 then return {'corrupt'} end
if cell.workspace~=workspace or cell.control_epoch~=control or cell.key_epoch~=key_epoch then return {'identity'} end
if cell.state_epoch~=epoch or cell.base_revision~=base or cell.branch_id~=branch or cell.request_id~=request
  or cell.op_id~=prepared_op or cell.sha256~=hash or cell.gap_token~=expected_gap then return {'conflict'} end
local ttl=redis.call('PTTL',KEYS[5]);if ttl<=0 or ttl>3600000 then return {'expired'} end
if cell.phase=='delivered' then
  local proof=cell.delivery
  if type(proof)~='table' or not boundary(proof.boundary) or proof.hop_only~=true
    or type(proof.confirmed_at_ms)~='number' or proof.confirmed_at_ms<0
    or proof.confirmed_at_ms>9007199254740991 or proof.confirmed_at_ms~=math.floor(proof.confirmed_at_ms)
    or type(proof.op_id)~='string' then return {'corrupt'} end
  if proof.op_id~=op or proof.boundary~=protocol then return {'op_conflict'} end
  return {'delivered',epoch,base}
elseif cell.delivery~=nil then return {'corrupt'} end
local clock=redis.call('TIME');local now=tonumber(clock[1])*1000+math.floor(tonumber(clock[2])/1000)
cell.phase='delivered'
cell.delivery={boundary=protocol,hop_only=true,confirmed_at_ms=now,op_id=op}
redis.call('SET',KEYS[5],cjson.encode(cell),'KEEPTTL')
return {'delivered',epoch,base}
