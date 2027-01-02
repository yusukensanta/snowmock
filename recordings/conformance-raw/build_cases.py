"""raw/<area>.json -> case files, through scripts/record/conformance.py"""
import json,sys,subprocess,os
sys.path.insert(0,'/tmp/claude-0/s/903295799087/scratchpad'); import rec
S='/tmp/claude-0/s/903295799087/scratchpad'; R='/home/user/snowmock'
AT=json.load(open(S+'/at.json'));MARK={('ddl.sequence','SELECT ~sq.NEXTVAL AS a'):['@any ["A"]'],('dml.insert_autoincrement','SELECT * FROM ~t ORDER BY id'):['@unordered','@any ["ID"]']}
ABOUT=json.load(open(S+'/about.json'))
for a in sys.argv[1:]:
    raw=json.load(open(f'{S}/raw/{a}.json'))
    t=[f'# {ABOUT[a]}',f'@recorded {AT[a]} 10.44.109 SNOWMOCK_CLAUDE_DB.VERIFY_CONF']
    ans={}
    for cid,steps in raw.items():
        t+=['','== '+cid]
        for k,s,x in steps: t+=MARK.get((cid,s),[]); t.append(f'{k} '+s.replace('\n','\n  '))
        ans[cid]=[[s,None if x==1 else x] for _,s,x in steps]
    p=f'{R}/clients/conformance/cases/core/{a}.txt'
    open(p,'w').write(rec.exchange('\n'.join(t)+'\n',('SNOWMOCK_CLAUDE_DB','VERIFY_CONF'),rec.PLACES)); json.dump(list(ans.items()),open(S+'/a.json','w'))
    subprocess.check_call(['python3',S+'/rec.py','fill',p,'SNOWMOCK_CLAUDE_DB.VERIFY_CONF',S+'/a.json'])
