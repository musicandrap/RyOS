#!/usr/bin/env python3
import os, re, sys, difflib
TARGET = sys.argv[1] if len(sys.argv) > 1 else '.'
BASE   = sys.argv[2] if len(sys.argv) > 2 else '../chronix'
ONLY   = sys.argv[3] if len(sys.argv) > 3 else ''
KW = set("as break const continue crate dyn else enum extern false fn for if impl in let loop match mod move mut pub ref return self Self static struct super trait true type unsafe use where while async await box do macro_rules union".split())
def strip(s): return re.sub(r'//[^\n]*','',re.sub(r'/\*.*?\*/','',s,flags=re.S))
TRE = re.compile(r"""(?P<ws>\s+)|(?P<life>'[A-Za-z_]\w*)|(?P<chr>'(\\.|[^'])')|(?P<str>"(\\.|[^"])*")|(?P<num>\b\d[\d_]*(\.\d+)?\w*)|(?P<id>[A-Za-z_]\w*)|(?P<p>::|->|=>|\.\.=|\.\.|==|!=|<=|>=|&&|\|\||<<|>>|[(){}\[\];,.:#@?$~^&|!<>=+\-*/%])""", re.X)
def toks(p):
    try: s=strip(open(p,encoding='utf-8',errors='replace').read())
    except: return []
    o=[]
    for m in TRE.finditer(s):
        k=m.lastgroup; v=m.group()
        if k=='ws': continue
        o.append(v if (k=='id' and v in KW) else ('ID' if k=='id' else {'str':'STR','num':'NUM','chr':'CHR','life':'LT'}.get(k,v)))
    return o
def rs(root):
    out=set()
    for dp,_,fs in os.walk(root):
        if '/target/' in dp+'/' or '/vendor/' in dp+'/' or '/.git/' in dp+'/': continue
        for f in fs:
            if f.endswith('.rs'): out.add(os.path.relpath(os.path.join(dp,f),root))
    return out
def mod(rel):
    p=rel.split('/'); return 'os/src/'+p[2] if p[:2]==['os','src'] and len(p)>=3 else p[0]
oset,cset=rs(TARGET),rs(BASE); tot=dup=0; per={}
for rel in sorted(oset):
    if ONLY and ONLY not in rel: continue
    ot=toks(os.path.join(TARGET,rel)); n=len(ot)
    if not n: continue
    tot+=n; m=mod(rel); per.setdefault(m,[0,0]); per[m][0]+=n; d=0
    if rel in cset:
        d=min(sum(b.size for b in difflib.SequenceMatcher(None,ot,toks(os.path.join(BASE,rel)),autojunk=False).get_matching_blocks()),n)
    dup+=d; per[m][1]+=d
P=lambda a,b: f"{100*a/b:.1f}%" if b else "0%"
print(f"重复率: {dup}/{tot} = {P(dup,tot)}" + (f"  [仅 {ONLY}]" if ONLY else ""))
for m,(t,d) in sorted(per.items(),key=lambda kv:-kv[1][1]):
    if d<400: continue
    print(f"  {m:22s} {d:>7}/{t:<7} {P(d,t)}")
