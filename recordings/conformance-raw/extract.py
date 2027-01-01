"""Raw answers of REC(...) calls out of this session's log: raw/<area>.json, by case id."""
import json,re,collections,sys
LOG='/root/.claude/projects/-home-user-snowmock/eb04bb97-9faf-5d76-b951-a83b5dcf0327.jsonl'
use={};res={}
for l in open(LOG):
    c=(json.loads(l).get('message') or {}).get('content')
    if not isinstance(c,list): continue
    for b in c:
        if b.get('type')=='tool_use' and b['name'].endswith('run_sql'): use[b['id']]=b['input']['sql']
        if b.get('type')=='tool_result' and b['tool_use_id'] in use:
            t=b['content']; res[b['tool_use_id']]=t if isinstance(t,str) else ''.join(x.get('text','') for x in t)
def cases(text):
    out=[];step=None
    for line in text.split('\n'):
        if line.startswith('== '): out.append([line[3:].strip(),[]]);step=None
        elif line[:2] in('> ','+ '): step=[line[0],line[2:]];out[-1][1].append(step)
        elif line.startswith('  ') and step: step[1]+='\n'+line[2:]
    return out
src={};ans={}
for i,sql in use.items():
    if 'VERIFY_CONF.REC($$' in sql:
        for cid,st in cases(sql.split('$$')[1]): src[cid]=st
    if i not in res or not res[i].startswith('{'): continue
    d=json.loads(res[i])['result_set'].get('data') or []
    if len(d)==1 and len(d[0])==1 and str(d[0][0]).startswith('[["'):
        for cid,a in json.loads(d[0][0]): ans[cid]=a
areas=collections.defaultdict(dict);bad=0
for cid,st in src.items():
    if cid.startswith('probe.'): continue
    a=ans.get(cid)
    if a is None: print('NO ANSWER',cid);bad+=1;continue
    assert len(a)==len(st),cid
    for (k,s),x in zip(st,a):
        if k=='+' and x!=1: print('SETUP FAILED',cid,s,x);bad+=1
    areas[cid.split('.')[0]][cid]=[[k,s,x] for (k,s),x in zip(st,a)]
for n,v in areas.items():
    json.dump(v,open(f'raw/{n}.json','w'),indent=0,ensure_ascii=False); print(n,len(v))
print('cases',sum(map(len,areas.values())),'bad',bad)
