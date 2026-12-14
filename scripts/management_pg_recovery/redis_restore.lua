-- Never-ready target only. Decode and validate ALL input and existing state
-- before mutation. No reset, DEL, expiration or Unknown-release operation.
local function unhex(value)
  if type(value)~='string' or #value%2~=0 or string.find(value,'[^0-9a-f]') then error('invalid encoded financial state') end
  return (string.gsub(value,'..',function(pair) return string.char(tonumber(pair,16)) end))
end
local function array(value)
  if type(value)~='table' then error('invalid financial array') end
  for key,_ in pairs(value) do
    if type(key)~='number' or key<1 or key>#value or key~=math.floor(key) then error('invalid financial array') end
  end
  return value
end
local input=cjson.decode(ARGV[1])
if type(input.marker)~='string' or input.marker=='' or type(input.binding)~='string'
   or #input.binding~=64 or string.find(input.binding,'[^0-9a-f]') then error('invalid recovery binding') end
local marker=input.marker
local marker_type=redis.call('TYPE',marker).ok
if marker_type~='none' and (marker_type~='string' or redis.call('GET',marker)~=input.binding or redis.call('PTTL',marker)~=-1) then return redis.error_reply('recovery marker conflict') end
local creating,seen={},{}
for _,node in ipairs(array(input.nodes)) do
  if type(node)~='table' or type(node.key)~='string' or node.key=='' or node.key==marker or seen[node.key] then error('invalid financial key') end
  seen[node.key]=true
  node.decoded={}
  local members={}
  if node.type=='hash' or node.type=='zset' then
    local values=array(node.type=='hash' and node.hash or node.zset)
    if #values==0 then error('empty financial key') end
    for _,pair in ipairs(values) do
      if #array(pair)~=2 then error('invalid financial pair') end
      local member,value=unhex(pair[1]),unhex(pair[2])
      if members[member] then error('duplicate financial member') end
      members[member]=true
      if node.type=='zset' and (not string.match(value,'^%d+$') or not tonumber(value) or tonumber(value)>9007199254740991) then error('invalid pending score') end
      table.insert(node.decoded,{member,value})
    end
  elseif node.type=='set' then
    if #array(node.set)==0 then error('empty financial key') end
    for _,value in ipairs(node.set) do
      local member=unhex(value)
      if members[member] then error('duplicate financial member') end
      members[member]=true;table.insert(node.decoded,member)
    end
  elseif node.type~='none' then error('unexpected financial input type') end
  if node.pttl~=(node.type=='none' and -2 or -1) then error('financial input TTL') end
end
for _,node in ipairs(input.nodes) do
  local kind=redis.call('TYPE',node.key).ok
  if kind=='none' then
    if node.type~='none' then table.insert(creating,node) end
  else
    if kind~=node.type or redis.call('PTTL',node.key)~=-1 then return redis.error_reply('target financial type or TTL conflict') end
    if kind=='hash' then
      if redis.call('HLEN',node.key)~=#node.decoded then return redis.error_reply('target financial fields conflict') end
      for _,pair in ipairs(node.decoded) do if redis.call('HGET',node.key,pair[1])~=pair[2] then return redis.error_reply('target financial value conflict') end end
    elseif kind=='set' then
      if redis.call('SCARD',node.key)~=#node.decoded then return redis.error_reply('target financial index conflict') end
      for _,member in ipairs(node.decoded) do if redis.call('SISMEMBER',node.key,member)~=1 then return redis.error_reply('target financial member conflict') end end
    elseif kind=='zset' then
      if redis.call('ZCARD',node.key)~=#node.decoded then return redis.error_reply('target pending index conflict') end
      for _,pair in ipairs(node.decoded) do if redis.call('ZSCORE',node.key,pair[1])~=pair[2] then return redis.error_reply('target pending member conflict') end end
    else return redis.error_reply('unexpected target financial state') end
  end
end
if input.verify_only==true then return cjson.encode({outcome='verified',binding=input.binding}) end
for _,node in ipairs(creating) do
  if node.type=='hash' then
    for _,pair in ipairs(node.decoded) do redis.call('HSET',node.key,pair[1],pair[2]) end
  elseif node.type=='set' then
    for _,member in ipairs(node.decoded) do redis.call('SADD',node.key,member) end
  elseif node.type=='zset' then
    for _,pair in ipairs(node.decoded) do redis.call('ZADD',node.key,pair[2],pair[1]) end
  end
end
redis.call('SET',marker,input.binding)
return cjson.encode({outcome=#creating>0 and 'restored' or 'existing',binding=input.binding})
