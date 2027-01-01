-- One opaque owned state. The existing Rust state machine is the only producer.
-- ARGV1 op_id; workspace/control/key epoch; expected state epoch/revision;
-- create flag; payload/hash; TTL/window; Redis-time deadline; capture age; branch; gap token.
local function kind(key) return redis.call('TYPE',key).ok end
local function integer(value)
  return type(value)=='string' and #value>0 and #value<=20 and value:match('^%d+$')
    and (#value==1 or value:sub(1,1)~='0')
    and (#value<20 or value<='18446744073709551615')
end
local function less(left,right)
  return #left<#right or (#left==#right and left<right)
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
if #KEYS~=4 or #ARGV~=15 then return {'bad_input'} end
for i=1,4 do for j=i+1,4 do if KEYS[i]==KEYS[j] then return {'bad_input'} end end end
local op,workspace,control,key_epoch,epoch,base,create,payload,hash,ttl,window,deadline,age,branch,expected_gap=unpack(ARGV)
if #expected_gap>192 or #branch==0 or #branch>256 or #op==0 or #op>192 or #workspace==0 or #control==0 or #epoch~=32 or not epoch:match('^[0-9a-f]+$')
  or not integer(key_epoch) or key_epoch=='0' or not integer(base)
  or (create~='0' and create~='1') or (create=='1' and base~='0')
  or not hex(hash,64)
  or not integer(ttl) or not integer(window) or not integer(deadline) or not integer(age) then return {'bad_input'} end
ttl=tonumber(ttl);window=tonumber(window);deadline=tonumber(deadline);age=tonumber(age)
if ttl<=0 or ttl>2147483647 or window<1 or window>4096 or deadline>9007199254740991 or age>2147483647 then return {'bad_input'} end
if redis.call('EXISTS',KEYS[3])~=0 then return {'deleted'} end
local index=kind(KEYS[2]);if index~='none' and index~='set' then return {'corrupt_index'} end
local gap_kind=kind(KEYS[4]);if gap_kind~='none' and gap_kind~='string' then return {'corrupt_gap'} end
local gap=redis.call('GET',KEYS[4]) or ''
if gap_kind=='string' and (#gap==0 or #gap>192) then return {'corrupt_gap'} end
if gap_kind=='string' and (index~='set' or redis.call('SISMEMBER',KEYS[2],KEYS[4])~=1) then return {'corrupt_index'} end
-- Only an exact stored operation may reconcile a gap token cleared by its own write.
if gap~=expected_gap and not (gap=='' and expected_gap~='') then return {'gap_conflict'} end
local state=kind(KEYS[1]);local cell
if state=='none' then
  if create~='1' or base~='0' then return {'missing'} end
  cell={schema_version='hiroute.gateway.agent-history-cell/v1',workspace=workspace,
    control_epoch=control,key_epoch=key_epoch,state_epoch=epoch,revision='0',ops={}}
elseif state=='string' then
  local ok;ok,cell=pcall(cjson.decode,redis.call('GET',KEYS[1]))
  if not ok or type(cell)~='table' or cell.schema_version~='hiroute.gateway.agent-history-cell/v1'
    or not integer(cell.revision) or cell.revision=='0' or type(cell.ops)~='table'
    or not hex(cell.state_epoch,32) or type(cell.payload)~='string' or not hex(cell.sha256,64)
    or type(cell.captured_at_ms)~='number' or cell.captured_at_ms<0
    or cell.captured_at_ms>9007199254740991 or cell.captured_at_ms~=math.floor(cell.captured_at_ms)
    then return {'corrupt'} end
  if index~='set' or redis.call('SISMEMBER',KEYS[2],KEYS[1])~=1 then return {'corrupt_index'} end
  local count=0;local ids={};local previous
  for n,seen in pairs(cell.ops) do
    count=count+1
    if type(n)~='number' or n<1 or n~=math.floor(n) or n>#cell.ops
      or type(seen)~='table' or type(seen.id)~='string' or #seen.id==0 or #seen.id>192
      or type(seen.gap_token)~='string' or #seen.gap_token>192
      or type(seen.branch_id)~='string' or #seen.branch_id==0 or #seen.branch_id>256
      or ids[seen.id] or not integer(seen.base) or increment(seen.base)~=seen.revision
      or not hex(seen.hash,64) or (seen.create~='0' and seen.create~='1')
      or (seen.create=='1' and seen.base~='0') then return {'corrupt'} end
    ids[seen.id]=true
  end
  if count==0 or count>4096 or count~=#cell.ops then return {'corrupt'} end
  for _,seen in ipairs(cell.ops) do
    if previous and seen.base~=previous then return {'corrupt'} end
    previous=seen.revision
  end
  if previous~=cell.revision then return {'corrupt'} end
  if cell.workspace~=workspace or cell.control_epoch~=control or cell.key_epoch~=key_epoch then return {'identity'} end
  if cell.state_epoch~=epoch then return {'conflict'} end
  for _,seen in ipairs(cell.ops) do
    if seen.id==op then
      if seen.base~=base or seen.hash~=hash or seen.create~=create or seen.branch_id~=branch or seen.gap_token~=expected_gap then return {'op_conflict'} end
      return {'applied',epoch,seen.revision}
    end
  end
  if gap~=expected_gap then return {'gap_conflict'} end
  if cell.revision~=base then
    if less(base,cell.ops[1].base) then return {'op_expired'} end
    return {'conflict'}
  end
elseif state~='none' then return {'corrupt'} end
if gap~=expected_gap then return {'gap_conflict'} end
local clock=redis.call('TIME');local now=tonumber(clock[1])*1000+math.floor(tonumber(clock[2])/1000)
if now>=deadline or deadline-now>ttl or age>now then return {'expired'} end
local revision=increment(base);if not revision then return {'revision_exhausted'} end
local ops=cell.ops;table.insert(ops,{id=op,base=base,hash=hash,create=create,revision=revision,branch_id=branch,gap_token=expected_gap})
while #ops>window do table.remove(ops,1) end
cell.revision=revision;cell.ops=ops;cell.payload=payload;cell.sha256=hash;cell.captured_at_ms=now-age
local encoded=cjson.encode(cell)
-- Index first: a failed final SET can leave only a harmless dangling index member.
-- SET atomically installs payload/revision/op proof with its own TTL.
redis.call('SADD',KEYS[2],KEYS[1])
local index_ttl=redis.call('PTTL',KEYS[2]);if index_ttl<ttl*2 then redis.call('PEXPIRE',KEYS[2],ttl*2) end
redis.call('SET',KEYS[1],encoded,'PX',ttl)
redis.call('DEL',KEYS[4])
redis.call('SREM',KEYS[2],KEYS[4])
return {'applied',epoch,revision}
