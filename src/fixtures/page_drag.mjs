// HTML c4aab9ee #drag-and-drop-processing-model and Pointer Events
// 7affe62f #suppressing-a-pointer-event-stream. Enter the native path.
(function () {
    const check=(claim,label)=>{if(!claim)throw Error(label+" ["+seen.join(",")+"] "+__trust.errors.join("|"));};
    const html=document.createElement("html"), body=document.createElement("body"), seen=[];
    document.append(html); html.append(body);
    body.innerHTML='<div id="s" draggable="true" itemscope itemtype="https://example.org/T" style="position:absolute;left:0;top:0;width:100px;height:100px"><span itemprop="label">value</span></div>'+
        '<div id="d" style="position:absolute;left:150px;top:0;width:100px;height:100px">drop</div>'+
        '<a id="a" href="/resource">link</a><img id="i" src="image.png"><input id="t" value="go">';
    const get=id=>document.getElementById(id);
    const source=get("s"), dest=get("d"), field=get("t");
    let saved, observed, payload, operation, protectedData, over, transfer, abortStart=false, dropEffect="move";
    for (const name of ["pointerdown","mousedown","gotpointercapture","dragstart","pointercancel",
        "lostpointercapture","drag","dragenter","dragover","drop","dragend","mouseup","click","dragleave"]) {
        body.addEventListener(name,e=>{
            seen.push(name);
            if (!e.isTrusted) throw Error("untrusted "+name);
        });
    }
    source.onpointerdown=e=>source.setPointerCapture(e.pointerId);
    source.ondragstart=e=>{
        saved=e.dataTransfer;
        observed=saved.getData("application/microdata+json");
        saved.setData("Text","hello"); saved.effectAllowed="copyMove";
        if(abortStart)e.preventDefault();
    };
    dest.ondragenter=e=>{
        e.preventDefault();
        protectedData=[e.dataTransfer.getData("text/plain"),e.dataTransfer.types.includes("text/plain")];
    };
    dest.ondragover=e=>{
        e.preventDefault();
        e.dataTransfer.dropEffect=dropEffect;
        over=e.dataTransfer;
    };
    dest.ondrop=e=>{
        transfer=e.dataTransfer;
        transfer.setData("text/plain","unwanted");
        payload=transfer.getData("text");
        e.preventDefault();
    };
    source.ondragend=e=>operation=e.dataTransfer.dropEffect;
    const down=()=>__trust.pointerButton(source.__id,true,40,40,40,40);
    const move=()=>__trust.hover(dest.__id,180,40,180,40);
    const up=()=>__trust.pointerButton(dest.__id,false,180,40,180,40);
    down(); move(); up();
    check(JSON.parse(observed).items[0].properties.label[0]==="value","microdata");
    check(seen.slice(0,6).join(",")==="pointerdown,mousedown,gotpointercapture,dragstart,pointercancel,lostpointercapture","capture order");
    check(seen.includes("dragover")&&seen.includes("drop")&&seen.at(-1)==="dragend"&&!seen.includes("mouseup")&&!seen.includes("click"),"drag lifecycle");
    check(protectedData.join("|")==="|true" && payload==="hello" && operation==="move","protected store");
    check(saved!==transfer && saved.types.length===0 && over.types.length===0 && transfer.types.length===0 &&
        transfer.getData("text")==="","store revoked");
    seen.length=0; dropEffect="link";
    down(); move(); up();
    check(!seen.includes("drop") && seen.includes("dragleave") && operation==="none","incompatible effect");
    seen.length=0; dropEffect="copy";
    down(); move(); __trust.key(null,"Escape","Escape",false,false,false,false,false,false); up();
    check(!seen.includes("drop") && !seen.includes("mouseup") && seen.filter(v=>v==="dragend").length===1 && operation==="none","canceled by escape");
    seen.length=0; abortStart=true;
    down(); move(); up();
    check(seen.includes("dragstart") && seen.includes("mouseup") && !seen.includes("pointercancel") && !seen.includes("dragend"),"canceled start");
    abortStart=false; seen.length=0;
    let edits=[];
    field.onbeforeinput=e=>edits.push(e.inputType);
    field.oninput=e=>edits.push(e.inputType);
    __trust.pageDrag("lift",source.__id);
    __trust.pageDrag("over",field.__id);
    __trust.pageDrag("drop",field.__id);
    check(field.value==="gohello" && edits.join("|")==="insertFromDrop|insertFromDrop","editing default");
    field.onbeforeinput=e=>e.preventDefault();
    __trust.pageDrag("lift",source.__id); __trust.pageDrag("drop",field.__id);
    check(field.value==="gohello" && operation==="none","canceled beforeinput");
    for (const id of ["a","i"]) {
        const el=get(id); let url, effect;
        el.ondragstart=e=>{url=e.dataTransfer.getData("URL");};
        dest.ondragenter=e=>{effect=e.dataTransfer.dropEffect;e.preventDefault();};
        __trust.pageDrag("lift",el.__id); __trust.pageDrag("drop",dest.__id);
        check(url===new URL(id==="a"?"/resource":"image.png",location.href).href,"drag URL "+id);
        check(effect===(id==="a"?"link":"copy"),"default effect "+id);
        el.draggable=false; seen.length=0;
        __trust.pageDrag("lift",el.__id);
        check(!seen.includes("dragstart"),"explicit draggable=false");
    }
    check(__trust.errors.length===0,"no listener errors");
    return "page-drag-ok";
})()
