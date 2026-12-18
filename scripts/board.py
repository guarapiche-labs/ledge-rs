#!/usr/bin/env python3
"""Planning-board helper (project "ledge-rs planning", Gian's account).

GitHub Apps can't access Projects owned by a personal account, so this uses
Gian's own `gh` login (needs the `project` scope; the bot token is removed
from the environment). Only board metadata is changed here; issues, labels,
PRs stay with the bot.

    scripts/board.py add N PRIORITY SIZE [TARGET_DATE]   # add issue/PR N, set fields
    scripts/board.py status N "In progress"              # Todo | In progress | Done

Priority: P1/P2/P3 (mirrors the label). Size: S/M/L (mirrors `size: *`).
Target date: the milestone due date (v0.1: 2027-01-31).
"""
import json,subprocess,sys
P="PVT_kwHOBbv9R84BwTT6"
def gql(q,**v):
    a=["gh","api","graphql","-f",f"query={q}"]+sum([["-f",f"{k}={x}"] for k,x in v.items()],[])
    r=subprocess.run(a,capture_output=True,text=True,env={k:v for k,v in __import__('os').environ.items() if k!="GH_TOKEN"})
    d=json.loads(r.stdout); assert not d.get("errors"),d; return d["data"]
f=gql('{node(id:"%s"){... on ProjectV2{fields(first:30){nodes{... on ProjectV2SingleSelectField{id name options{id name}} ... on ProjectV2Field{id name}}}}}}'%P)["node"]
F={x["name"]:x for x in f["fields"]["nodes"] if "name" in x}
items={}; cur=None
while True:
    after=f',after:"{cur}"' if cur else ''
    pg=gql('{node(id:"%s"){... on ProjectV2{items(first:100%s){pageInfo{hasNextPage endCursor} nodes{id content{... on Issue{number} ... on PullRequest{number}}}}}}}'%(P,after))["node"]["items"]
    items.update({i["content"].get("number"):i["id"] for i in pg["nodes"] if i["content"]})
    if not pg["pageInfo"]["hasNextPage"]: break
    cur=pg["pageInfo"]["endCursor"]
def item(n):
    if n not in items:
        iid=gql('{repository(owner:"gfvioli",name:"ledge-rs"){issueOrPullRequest(number:%d){... on Issue{id} ... on PullRequest{id}}}}'%n)["repository"]["issueOrPullRequest"]["id"]
        items[n]=gql('mutation($p:ID!,$c:ID!){addProjectV2ItemById(input:{projectId:$p,contentId:$c}){item{id}}}',p=P,c=iid)["addProjectV2ItemById"]["item"]["id"]
    return items[n]
def setf(n,fn,val):
    if fn in("Priority","Size","Status"):
        o=[o["id"] for o in F[fn]["options"] if o["name"]==val][0]; v='{singleSelectOptionId:"%s"}'%o
    else: v='{date:"%s"}'%val
    gql('mutation($p:ID!,$i:ID!,$f:ID!){updateProjectV2ItemFieldValue(input:{projectId:$p,itemId:$i,fieldId:$f,value:%s}){projectV2Item{id}}}'%v,p=P,i=item(n),f=F[fn]["id"])
cmd=sys.argv[1]; n=int(sys.argv[2])
if cmd=="add":
    pr,sz=sys.argv[3],sys.argv[4]; setf(n,"Priority",pr); setf(n,"Size",sz)
    if len(sys.argv)>5: setf(n,"Target date",sys.argv[5])
elif cmd=="status": setf(n,"Status",sys.argv[3])
print(cmd,n,"ok")
