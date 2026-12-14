-- KEYS: the current and previous aliases keys. ARGV: op_id, common realm prefix, alias TTL in ms.
local roots = {}
for _, key in ipairs(KEYS) do
  if string.sub(key, -7) ~= 'aliases' then return {-1} end
  table.insert(roots, string.sub(key, 1, -8))
end
if #roots ~= 2 then return {-1} end
local fenced = false
for _, base in ipairs(roots) do
  if not realm_valid(base, ARGV[2]) then return {-1} end
  local aliases_type = redis.call('TYPE', base .. 'aliases').ok
  local barrier_type = redis.call('TYPE', base .. 'barrier').ok
  if aliases_type ~= 'none' and aliases_type ~= 'set' then return {-1} end
  if barrier_type ~= 'none' and barrier_type ~= 'string' then return {-1} end
  if aliases_type == 'set' then
    for _, alias in ipairs(redis.call('SMEMBERS', base .. 'aliases')) do
      if not realm_valid(alias, ARGV[2]) then return {-1} end
    end
  end
  if barrier_type == 'string' then fenced = true end
end
if not fenced then
  local ttl = tonumber(ARGV[3])
  if not ttl or not string.match(ARGV[3], '^[1-9]%d*$') or ttl > 9007199254740991 then return {-1} end
  -- Every completed invalidation fences its whole component. Healthy admission
  -- therefore examines only the two verified roots, independently of the number
  -- of earlier HMAC rotations. Preserve any longer expiry already recorded.
  for i, key in ipairs(KEYS) do
    redis.call('SADD', key, roots[3 - i])
    if redis.call('PTTL', key) < ttl then redis.call('PEXPIRE', key, ARGV[3]) end
  end
  return {1}
end
-- A link can arrive after deletion. Discover and fence every newly linked
-- generation before any caller reads or initializes one of its Store branches.
local bases, generation = collect(roots, ARGV[2])
if not bases then return {-1} end
local members = indexed_members(bases)
if not members then return {-1} end
fence_and_clear(bases, members, generation)
return {1}
