-- Shared helpers for the management invalidation and verified HMAC transition.
-- All dynamic keys stay in the supplied workspace/control-epoch realm prefix.
local function realm_valid(base, prefix)
  if string.sub(base, 1, #prefix) ~= prefix or string.sub(base, -1) ~= ':' then return false end
  local session = string.sub(base, #prefix + 1, -2)
  return #session > 0 and #session <= 256 and string.match(session, '^[%w_-]+$') ~= nil
end

local function digest_valid(value)
  return #value == 64 and string.match(value, '^[0-9a-f]+$') ~= nil
end

local function member_valid(key, base)
  if string.sub(key, 1, #base) ~= base then return false end
  local family, digest, suffix = string.match(string.sub(key, #base + 1), '^([a-z]+):([0-9a-f]+)(.*)$')
  if not family or not digest_valid(digest) then return false end
  if family == 'ah' then return suffix == '' or suffix == ':prepared' or suffix == ':gap' end
  if family == 'hold' then return string.sub(suffix, 1, 1) == ':' and digest_valid(string.sub(suffix, 2)) end
  if family == 'reasoning' then
    return suffix == '' or suffix == ':lru' or suffix == ':operations' or suffix == ':expiry' or suffix == ':prepared'
  end
  return false
end

local function collect(roots, prefix)
  local bases, seen, generation = {}, {}, nil
  for _, base in ipairs(roots) do
    if not realm_valid(base, prefix) then return nil end
    if not seen[base] then seen[base] = true; table.insert(bases, base) end
  end
  local cursor = 1
  while cursor <= #bases do
    local base = bases[cursor]
    local aliases_type = redis.call('TYPE', base .. 'aliases').ok
    local barrier_type = redis.call('TYPE', base .. 'barrier').ok
    local index_type = redis.call('TYPE', base .. 'index').ok
    if aliases_type ~= 'none' and aliases_type ~= 'set' then return nil end
    if barrier_type ~= 'none' and barrier_type ~= 'string' then return nil end
    if index_type ~= 'none' and index_type ~= 'set' then return nil end
    if barrier_type == 'string' then
      local value = redis.call('GET', base .. 'barrier')
      if not value or #value == 0 or #value > 128 then return nil end
      if not generation or value < generation then generation = value end
    end
    if aliases_type == 'set' then
      for _, alias in ipairs(redis.call('SMEMBERS', base .. 'aliases')) do
        if not realm_valid(alias, prefix) then return nil end
        if not seen[alias] then seen[alias] = true; table.insert(bases, alias) end
      end
    end
    cursor = cursor + 1
  end
  table.sort(bases)
  return bases, generation
end

local function indexed_members(bases)
  local members = {}
  for _, base in ipairs(bases) do
    for _, member in ipairs(redis.call('SMEMBERS', base .. 'index')) do
      if not member_valid(member, base) then return nil end
      table.insert(members, member)
    end
  end
  return members
end

local function fence_and_clear(bases, members, generation)
  for _, base in ipairs(bases) do redis.call('SET', base .. 'barrier', generation) end
  local removed = 0
  for _, member in ipairs(members) do removed = removed + redis.call('DEL', member) end
  for _, base in ipairs(bases) do
    removed = removed + redis.call('DEL', base .. 'index')
    redis.call('DEL', base .. 'aliases')
  end
  return removed
end
