-- KEYS: one observed session index. ARGV: op_id, common realm prefix.
if #KEYS ~= 1 or string.sub(KEYS[1], -5) ~= 'index' then return {-1} end
local bases, generation = collect({string.sub(KEYS[1], 1, -6)}, ARGV[2])
if not bases then return {-1} end
local members = indexed_members(bases)
if not members then return {-1} end
generation = generation or ARGV[1]
-- Retain barriers without expiry until the owner can prove no old operation is
-- replayable. The whole component is fenced before the first data deletion.
local removed = fence_and_clear(bases, members, generation)
return {1, generation, #bases, removed}
