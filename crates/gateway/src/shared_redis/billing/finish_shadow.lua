-- Shadow rows have a committed PG disposition and no recovery-retention need.
-- Preflight both writes before XACK so a restricted cleanup ACL retains the PEL.
if not redis.acl_check_cmd('XACK', KEYS[1], ARGV[1], ARGV[2]) or
   not redis.acl_check_cmd('XDEL', KEYS[1], ARGV[2]) then
    return redis.error_reply('NOPERM shadow cleanup requires XACK and XDEL')
end
local acknowledged = redis.call('XACK', KEYS[1], ARGV[1], ARGV[2])
if acknowledged == 0 then
    return {0, 0}
end
return {acknowledged, redis.call('XDEL', KEYS[1], ARGV[2])}
