-- Read-only binary-safe snapshot of the explicitly selected financial keys.
local function hex(value)
  local result={}
  for i=1,#value do result[i]=string.format('%02x',string.byte(value,i)) end
  return table.concat(result)
end
local keys=cjson.decode(ARGV[1])
local result={}
for _,key in ipairs(keys) do
  local kind=redis.call('TYPE',key).ok
  local node={key=key,type=kind,pttl=redis.call('PTTL',key)}
  if kind=='hash' then
    local values=redis.call('HGETALL',key);node.hash={}
    for i=1,#values,2 do table.insert(node.hash,{hex(values[i]),hex(values[i+1])}) end
  elseif kind=='set' then
    node.set={};for _,value in ipairs(redis.call('SMEMBERS',key)) do table.insert(node.set,hex(value)) end
  elseif kind=='zset' then
    local values=redis.call('ZRANGE',key,0,-1,'WITHSCORES');node.zset={}
    for i=1,#values,2 do table.insert(node.zset,{hex(values[i]),hex(values[i+1])}) end
  elseif kind~='none' then return redis.error_reply('unexpected financial key type') end
  table.insert(result,node)
end
return cjson.encode(result)
