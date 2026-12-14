#!/usr/bin/env python3
"""Offline execution of session Store Lua fences and shared-index lifetime rules.

Requires a Lua 5.1+ interpreter on PATH. Executes the production scripts against
an in-memory Redis command double, without binding a listener or contacting Redis.
Real Redis and product acceptance remain owned by the joint host harness.
"""
import argparse
from pathlib import Path
import shutil
import subprocess
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[1]
GATEWAY = ROOT / "crates/gateway/src"

# Only commands reached by the cases below are provided. An unexpected command
# fails the test, so a new product path cannot silently become a passing no-op.
REDIS = r'''
unpack = unpack or table.unpack
local database, mutations = {}, 0
local function entry(key, kind)
    if database[key] then assert(database[key].kind == kind); return database[key] end
    local result = {kind=kind, value={}, ttl=-1}
    database[key] = result
    return result
end
redis = {call=function(command, key, ...)
    local args={...}; local row=database[key]
    if command=='EXISTS' then return row and 1 or 0 end
    if command=='TYPE' then return {ok=row and row.kind or 'none'} end
    if command=='PTTL' then return row and row.ttl or -2 end
    if command=='TIME' then return {'100000', '0'} end
    if command=='SMEMBERS' then
        local values={}
        if row then for member in pairs(row.value) do values[#values+1]=member end end
        table.sort(values)
        return values
    end
    if command=='SISMEMBER' then return row and row.value[args[1]] and 1 or 0 end
    if command=='HGET' then return row and row.value[args[1]] or false end
    if command=='HMGET' then
        local result={}; for _,field in ipairs(args) do result[#result+1]=row and row.value[field] or false end
        return result
    end
    if command=='GET' then return row and row.value or false end
    if command=='ZCARD' then
        local count=0; if row then for _ in pairs(row.value) do count=count+1 end end; return count
    end
    if command=='ZRANGE' or command=='ZRANGEBYSCORE' then return {} end
    if command=='ZSCORE' then return row and row.value[args[1]] or false end
    if before_mutation then before_mutation(command,key,args) end
    mutations=mutations+1
    if command=='SET' then database[key]={kind='string',value=args[1],ttl=-1}; return 'OK' end
    if command=='DEL' then database[key]=nil; return row and 1 or 0 end
    if command=='SADD' then
        row=entry(key,'set'); for _,member in ipairs(args) do row.value[member]=true end; return 1
    end
    if command=='PEXPIRE' then if row then row.ttl=tonumber(args[1]); return 1 end; return 0 end
    if command=='HSET' then
        row=entry(key,'hash'); for i=1,#args,2 do row.value[args[i]]=args[i+1] end; return 1
    end
    if command=='HINCRBY' then
        row=entry(key,'hash'); local value=tonumber(row.value[args[1]] or 0)+tonumber(args[2]); row.value[args[1]]=tostring(value); return value
    end
    if command=='ZADD' then row=entry(key,'zset'); row.value[args[2]]=args[1]; return 1 end
    if command=='HDEL' or command=='ZREM' then if row then row.value[args[1]]=nil end; return 1 end
    error('unexpected Redis command '..command)
end, sha1hex=function() return string.rep('a',40) end}
cjson = {encode=function() return '{}' end}
'''


def lua_literal(value):
    # Lua long strings preserve the production bytes, including quote escapes.
    level = "="
    while "]" + level + "]" in value:
        level += "="
    return "[" + level + "[" + value + "]" + level + "]"


def hold_script(name):
    source = (GATEWAY / "context_hold/shared.rs").read_text()
    return source.split(f'const {name}: &str = r#"', 1)[1].split('"#;', 1)[0]


class SessionStoreScripts(unittest.TestCase):
    interpreter = None

    def execute(self, script, setup, assertions):
        wrapper = REDIS + "\n" + setup + "\nlocal source=" + lua_literal(script)
        wrapper += "\nlocal result=assert((loadstring or load)(source))()\n" + assertions
        with tempfile.TemporaryDirectory(prefix="hiroute-session-lua-") as directory:
            path = Path(directory) / "case.lua"
            path.write_text(wrapper)
            result = subprocess.run([self.interpreter, str(path)], text=True,
                                    capture_output=True, check=False)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)

    def test_every_store_operation_rejects_a_barrier_before_mutation(self):
        cases = [
            (hold_script("READ"), "{'state','index','barrier'}", "{}", -1),
            (hold_script("WRITE"), "{'state','index','barrier'}", "{}", 0),
            ((GATEWAY / "agent_turn_history/shared/read.lua").read_text(),
             "{'state','index','barrier','gap'}", "{'op','workspace','control','1'}", 'deleted'),
            ((GATEWAY / "agent_turn_history/shared/gap.lua").read_text(),
             "{'state','index','barrier','gap'}", "{'op','3600000'}", 'deleted'),
            ((GATEWAY / "agent_turn_history/shared/cas.lua").read_text(),
             "{'state','index','barrier','gap'}",
             "{'op','workspace','control','1',string.rep('a',32),'0','1','payload',string.rep('a',64),'3600000','64','100000001','0','branch',''}", 'deleted'),
            ((GATEWAY / "agent_turn_history/shared/prepared.lua").read_text(),
             "{'state','index','barrier','gap','prepared'}",
             "{'op','workspace','control','1',string.rep('a',32),'0','branch','request','payload',string.rep('a',64),'3600000','100000001',''}", 'deleted'),
        ]
        for name in ("read", "write", "prepare"):
            cases.append(((GATEWAY / f"responses_reasoning/{name}.lua").read_text(),
                          "{'state','lru','index','barrier','operations','expiry','prepared'}", "{}", -1))
        for ordinal, (script, keys, args, expected) in enumerate(cases):
            with self.subTest(operation=ordinal):
                setup = f"KEYS={keys}; ARGV={args}\ndatabase.barrier={{kind='string',value='deleted',ttl=-1}}"
                expected = repr(expected) if isinstance(expected, str) else str(expected)
                self.execute(script, setup,
                             "local code=type(result)=='table' and result[1] or result\n"
                             f"assert(code=={expected}); assert(mutations==0, 'barrier path mutated Redis')")

    def governance_script(self, operation):
        root = GATEWAY / "shared_state"
        return (root / "namespace.lua").read_text() + (root / f"{operation}.lua").read_text()

    def test_linked_realms_are_fenced_before_indexed_payload_deletion(self):
        script = self.governance_script("invalidate")
        setup = r'''
local prefix='workspace:session:realm:'
local current,old=prefix..'current:',prefix..'previous:'
local digest=string.rep('a',64)
local members={current..'ah:'..digest,current..'ah:'..digest..':gap',
    current..'ah:'..digest..':prepared',current..'hold:'..digest..':'..digest,
    old..'reasoning:'..digest,old..'reasoning:'..digest..':lru',
    old..'reasoning:'..digest..':operations',old..'reasoning:'..digest..':expiry',
    old..'reasoning:'..digest..':prepared'}
database[current..'aliases']={kind='set',value={[old]=true},ttl=-1}
database[old..'aliases']={kind='set',value={[current]=true},ttl=-1}
database[current..'index']={kind='set',value={},ttl=7200000}
database[old..'index']={kind='set',value={},ttl=3600000}
for _,member in ipairs(members) do
    database[member]={kind='string',value='private payload',ttl=3600000}
    local base=string.sub(member,1,#current)==current and current or old
    database[base..'index'].value[member]=true
end
before_mutation=function(command)
    if command=='DEL' then
        assert(database[current..'barrier'].value=='operation-1')
        assert(database[old..'barrier'].value=='operation-1')
    end
end
KEYS={current..'index'}; ARGV={'operation-1',prefix}
'''
        assertions = r'''
assert(result[1]==1 and result[2]=='operation-1' and result[3]==2 and result[4]==11)
for _,member in ipairs(members) do assert(database[member]==nil) end
assert(database[current..'index']==nil and database[old..'index']==nil)
assert(database[current..'barrier'].ttl==-1 and database[old..'barrier'].ttl==-1)
ARGV[1]='retry-operation'
local repeated=assert((loadstring or load)(source))()
assert(repeated[1]==1 and repeated[2]=='operation-1' and repeated[4]==0)
'''
        self.execute(script, setup, assertions)

    def test_foreign_index_member_rejects_deletion_without_mutation(self):
        setup = r'''
KEYS={'workspace:session:realm:current:index'}
ARGV={'operation-1','workspace:session:realm:'}
database[KEYS[1]]={kind='set',value={['other-workspace:session:foreign']=true},ttl=3600000}
'''
        self.execute(self.governance_script("invalidate"), setup,
                     "assert(result[1]==-1); assert(mutations==0)")

    def test_hmac_transition_chain_discovers_retired_generations(self):
        setup = r'''
local prefix='workspace:session:realm:'
local retired,middle,current=prefix..'retired:',prefix..'middle:',prefix..'current:'
database[retired..'aliases']={kind='set',value={[middle]=true},ttl=-1}
database[middle..'aliases']={kind='set',value={[retired]=true,[current]=true},ttl=-1}
database[current..'aliases']={kind='set',value={[middle]=true},ttl=-1}
KEYS={middle..'index'}; ARGV={'delete-middle',prefix}
'''
        self.execute(self.governance_script("invalidate"), setup, r'''
assert(result[1]==1 and result[3]==3)
for _,base in ipairs({retired,middle,current}) do
    assert(database[base..'barrier'].value=='delete-middle')
end
''')

    def test_foreign_alias_rejects_link_and_deletion_without_mutation(self):
        for operation in ("link", "invalidate"):
            with self.subTest(operation=operation):
                setup = r'''
local prefix='workspace:session:realm:'
local current,old=prefix..'current:',prefix..'previous:'
database[current..'aliases']={kind='set',value={['other-workspace:session:foreign:']=true},ttl=-1}
ARGV={'operation-1',prefix}
'''
                if operation == "link":
                    setup += "\nARGV[3]='2147487647'"
                keys = "{current..'aliases',old..'aliases'}" if operation == "link" else "{current..'index'}"
                self.execute(self.governance_script(operation), setup + f"\nKEYS={keys}",
                             "assert(result[1]==-1); assert(mutations==0)")

    def test_late_hmac_link_propagates_the_retained_barrier(self):
        setup = r'''
local prefix='workspace:session:realm:'
local current,old=prefix..'current:',prefix..'previous:'
KEYS={current..'aliases',old..'aliases'}; ARGV={'link-operation',prefix,'2147487647'}
database[old..'barrier']={kind='string',value='original-deletion',ttl=-1}
local state=current..'reasoning:'..string.rep('a',64)
database[current..'index']={kind='set',value={[state]=true},ttl=3600000}
database[state]={kind='hash',value={},ttl=3600000}
before_mutation=function(command)
    if command=='DEL' then
        assert(database[current..'barrier'].value=='original-deletion')
        assert(database[old..'barrier'].value=='original-deletion')
    end
end
'''
        self.execute(self.governance_script("link"), setup, r'''
assert(result[1]==1)
assert(database[current..'barrier'].value=='original-deletion')
assert(database[current..'barrier'].ttl==-1)
assert(database[state]==nil and database[current..'index']==nil)
''')

    def test_verified_hmac_link_expires_both_transition_directions(self):
        setup = r'''
local prefix='workspace:session:realm:'
local current,old=prefix..'current:',prefix..'previous:'
KEYS={current..'aliases',old..'aliases'}; ARGV={'link-operation',prefix,'2147487647'}
'''
        self.execute(self.governance_script("link"), setup, r'''
assert(result[1]==1)
assert(database[current..'aliases'].value[old])
assert(database[old..'aliases'].value[current])
assert(database[current..'aliases'].ttl==2147487647)
assert(database[old..'aliases'].ttl==2147487647)
assert(database[current..'barrier']==nil and database[old..'barrier']==nil)
-- Linking again also repairs a persistent legacy set, and keeps longer TTLs.
database[current..'aliases'].ttl=-1
database[old..'aliases'].ttl=2147497647
assert(assert((loadstring or load)(source))()[1]==1)
assert(database[current..'aliases'].ttl==2147487647)
assert(database[old..'aliases'].ttl==2147497647)
-- A later call can refresh both sets without adding another edge.
ARGV[3]='2147507647'
assert(assert((loadstring or load)(source))()[1]==1)
assert(database[current..'aliases'].ttl==2147507647)
assert(database[old..'aliases'].ttl==2147507647)
''')

    def test_previous_hmac_reasoning_read_preserves_index_and_state(self):
        script = (GATEWAY / "responses_reasoning/read.lua").read_text()
        setup = "KEYS={'state','lru','index','barrier','operations','expiry','prepared'}\n"
        setup += "ARGV={'read','3600000','8192','0'}\n"
        setup += "database.index={kind='set',value={state=true},ttl=7200000}\n"
        setup += "database.state={kind='hash',value={_epoch=string.rep('a',32),_revision='1'},ttl=3000}\n"
        self.execute(script, setup,
                     "assert(mutations==0); assert(database.index.ttl==7200000); assert(database.state.ttl==3000)")

    def test_reasoning_preserves_longer_store_index_lifetime(self):
        for name in ("read", "write", "prepare"):
            script = (GATEWAY / f"responses_reasoning/{name}.lua").read_text()
            for initial in (1000, 7200000):
                with self.subTest(operation=name, index_ttl=initial):
                    args = {
                        "read": "{'read','3600000','8192','1'}",
                        "write": "{'op','3600000','8192',string.rep('a',32),'1',string.rep('a',64)..'1'}",
                        "prepare": "{'op',string.rep('a',32),'1','3600000','8192'}",
                    }[name]
                    setup = "KEYS={'state','lru','index','barrier','operations','expiry','prepared'}\n"
                    setup += f"ARGV={args}\ndatabase.index={{kind='set',value={{state=true}},ttl={initial}}}\n"
                    setup += "database.state={kind='hash',value={_epoch=string.rep('a',32),_revision='1'},ttl=3600000}\n"
                    self.execute(script, setup,
                                 f"assert(database.index.ttl=={max(initial, 3600000)}, 'common index lifetime shortened')")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--lua", default=shutil.which("lua"), help="Lua 5.1+ executable")
    arguments = parser.parse_args()
    if not arguments.lua:
        parser.error("Lua 5.1+ is required for offline production-script execution")
    SessionStoreScripts.interpreter = arguments.lua
    unittest.main(argv=[__file__])
