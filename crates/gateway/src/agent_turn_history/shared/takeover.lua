-- Atomic read of main state and its latest bounded takeover candidate.
local function read_main()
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
if #KEYS~=5 or #ARGV~=4 then return {'bad_input'} end
for i=1,5 do for j=i+1,5 do if KEYS[i]==KEYS[j] then return {'bad_input'} end end end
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

end
local main=read_main()
if main[1]~='loaded' and main[1]~='missing' then return {'bundle',main,{'rejected'}} end
local function kind(key) return redis.call('TYPE',key).ok end
local function integer(v)
  return type(v)=='string' and #v>0 and #v<=20 and v:match('^%d+$')
    and (#v==1 or v:sub(1,1)~='0') and (#v<20 or v<='18446744073709551615')
end
local function hex(v,n) return type(v)=='string' and #v==n and v:match('^[0-9a-f]+$') end
local function less(a,b) return #a<#b or (#a==#b and a<b) end
local function increment(v)
  if v=='18446744073709551615' then return nil end
  local result='';local carry=1
  for i=#v,1,-1 do local n=tonumber(v:sub(i,i))+carry;if n==10 then n=0;carry=1 else carry=0 end;result=tostring(n)..result end
  if carry==1 then result='1'..result end;return result
end
local function candidate()
  local state=kind(KEYS[5]);if state=='none' then return {'missing'} end
  if state~='string' then return {'rejected'} end
  if redis.call('SISMEMBER',KEYS[2],KEYS[5])~=1 then return {'rejected'} end
  local ok,cell=pcall(cjson.decode,redis.call('GET',KEYS[5]))
  if not ok or type(cell)~='table' or cell.schema_version~='hiroute.gateway.agent-history-prepared-cell/v1'
    or (cell.phase~='prepared' and cell.phase~='delivered') or not hex(cell.state_epoch,32)
    or not integer(cell.base_revision) or type(cell.branch_id)~='string' or #cell.branch_id==0 or #cell.branch_id>256
    or type(cell.request_id)~='string' or #cell.request_id==0 or #cell.request_id>256
    or type(cell.op_id)~='string' or #cell.op_id==0 or #cell.op_id>192
    or type(cell.payload)~='string' or not hex(cell.sha256,64)
    or type(cell.gap_token)~='string' or #cell.gap_token>192
    or not integer(cell.ttl_ms) or tonumber(cell.ttl_ms)<=0 or tonumber(cell.ttl_ms)>3600000
    or not integer(cell.deadline_ms) or tonumber(cell.deadline_ms)>9007199254740991 then return {'rejected'} end
  if cell.workspace~=ARGV[2] or cell.control_epoch~=ARGV[3] or cell.key_epoch~=ARGV[4] then return {'rejected'} end
  local now_ms=tonumber(main[1]=='loaded' and main[6] or main[2])
  if type(cell.written_at_ms)~='number' or cell.written_at_ms<0 or cell.written_at_ms>now_ms
    or cell.written_at_ms~=math.floor(cell.written_at_ms) then return {'rejected'} end
  local ttl=redis.call('PTTL',KEYS[5]);if ttl<=0 or ttl>3600000 then return {'rejected'} end
  local main_branch='';local last;local advanced=false
  if main[1]=='missing' then
    if cell.base_revision~='0' then return {'rejected'} end
  elseif cell.state_epoch~=main[2] or (cell.base_revision~=main[3] and not less(cell.base_revision,main[3])) then return {'rejected'} end
  if main[1]=='loaded' then
    local ok,history=pcall(cjson.decode,redis.call('GET',KEYS[1]))
    if not ok or type(history.ops)~='table' or #history.ops==0 then return {'rejected'} end
    last=history.ops[#history.ops]
    if type(last)~='table' or not integer(last.base) or increment(last.base)~=main[3] or last.revision~=main[3]
      or type(last.branch_id)~='string' or #last.branch_id==0 or #last.branch_id>256 then return {'rejected'} end
    main_branch=last.branch_id
    advanced=less(cell.base_revision,main[3])
  end
  local gap=main[1]=='loaded' and main[9] or main[3]
  local gap_consumption='matched'
  -- A live marker after an advanced main CAS is an unconsumed newer gap.
  -- An old candidate token that is now absent may be obsolete/out of window;
  -- only a completed main actor + current strong input may supersede it in Rust.
  if advanced and gap~='' then return {'rejected'} end
  if gap~=cell.gap_token then
    if gap~='' or cell.gap_token=='' or not advanced then return {'rejected'} end
    if last.base~=cell.base_revision or last.branch_id~=cell.branch_id or last.gap_token~=cell.gap_token then
      gap_consumption='obsolete'
    end
  end
  if cell.phase=='delivered' then
    local proof=cell.delivery
    if type(proof)~='table' or proof.hop_only~=true or proof.op_id~='delivered:'..cell.op_id
      or (proof.boundary~='http1_chunked_terminal' and proof.boundary~='http1_content_length' and proof.boundary~='http2_end_stream')
      or type(proof.confirmed_at_ms)~='number' or proof.confirmed_at_ms<cell.written_at_ms or proof.confirmed_at_ms>now_ms
      or proof.confirmed_at_ms~=math.floor(proof.confirmed_at_ms) then return {'rejected'} end
  elseif cell.delivery~=nil then return {'rejected'} end
  return {'candidate',cell.payload,cell.sha256,cell.phase,cell.state_epoch,cell.base_revision,
    cell.branch_id,cell.request_id,cell.op_id,string.format('%.0f',now_ms),
    string.format('%.0f',cell.written_at_ms),tostring(ttl),main_branch,gap_consumption}
end
return {'bundle',main,candidate()}
