// HTML #the-details-element and #queue-a-details-toggle-event-task.
(() => {
    const verify=(ok,label)=>{ if (!ok) throw Error(label); };
    const c=document.createElement("section");
    document.body.append(c);
    c.innerHTML='<details name=x id=a open="old"><p>secret</p><summary>A</summary></details>'+
        '<details name=x id=b><summary>B</summary></details><details name=x id=c open></details>';
    const [a,b,d]=c.children;
    const changes=[],events=[];
    for (const node of [a,b,d]) node.ontoggle=e=>{
        events.push([node.id,e.oldState,e.newState,e.isTrusted,e.bubbles,e.cancelable,e.source===null].join("/"));
    };
    const attr=a.getAttributeNode("open");
    const observer=new MutationObserver(records=>changes.push(...records));
    observer.observe(c,{attributes:true,subtree:true,attributeOldValue:true,attributeFilter:["open"]});
    verify(a.open && !b.open && !d.open,"parser insertion");
    b.open=true;
    verify(!a.open && b.open && attr.ownerElement===null && attr.value==="old","automatic removal detaches original Attr");
    verify(!events.length,"toggle during mutation");
    const records=observer.takeRecords();
    verify(records.length===2 && records[0].target===b && records[0].oldValue===null &&
        records[1].target===a && records[1].oldValue==="old","ordered open attribute records");
    for (let i=0;i<50 && __trust.hasPlatformTask();i++) __trust.runPlatformTask();
    verify(events.join()==="c/closed/closed/true/false/false/true,b/closed/open/true/false/false/true,a/closed/closed/true/false/false/true","event order "+events);
    events.length=0;
    for (let i=0;i<100;i++) b.open=!b.open;
    __trust.runPlatformTask();
    verify(events.join()==="b/open/open/true/false/false/true","coalescing "+events);
    const box=document.createElement("div");
    const shadow=box.attachShadow({mode:"open"});
    shadow.innerHTML='<details name=x open id=independent></details>';
    document.body.append(box);
    verify(shadow.firstElementChild.open && b.open,"independent shadow group");
    const parsed=new DOMParser().parseFromString('<details open ontoggle="throw 1"></details>',"text/html");
    const element=parsed.querySelector("details");
    verify(element.ontoggle===null,"raw inactive handler");
    let inactive=0;
    element.ontoggle=()=>inactive++;
    for(let i=0;i<50 && __trust.hasPlatformTask();i++) __trust.runPlatformTask();
    verify(inactive===1,"assigned detached document callback");
    return "details-ok";
})()
