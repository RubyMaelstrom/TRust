// WHATWG HTML #checkbox-state-(type=checkbox), native mouse and touch.
(() => {
    const check = (v, message) => { if (!v) throw Error(message); };
    const field = document.body.appendChild(document.createElement('fieldset'));
    field.style.cssText = "border:0;margin:0;padding:0";
    function drag(label, positions, state, events, opts = {}) {
        const input = document.createElement('input');
        input.type = 'checkbox';
        input.switch = true;
        input.checked = !!opts.checked;
        input.style.cssText = "position:absolute;left:100px;top:80px;margin:0;border:0;padding:0;" +
            (opts.vertical ? "width:24px;height:60px;writing-mode:vertical-rl;" : "width:60px;height:24px;") +
            (opts.rtl ? 'direction:rtl;' : '') + (opts.css || '');
        field.appendChild(input);
        input.disabled = !!opts.disabled;
        const seen = [];
        for (const name of ['click', 'input', 'change']) input.addEventListener(name, e => {
            seen.push((e.isTrusted ? '' : 'synthetic-') + name);
            if(name === 'click') {
                seen.push(e.pointerType);
                if (opts.prevent) e.preventDefault();
            }
        });
        if (opts.mutate) input.addEventListener('pointermove', () => opts.mutate(input), {once:true});
        const point = fraction => {
            const offset = (opts.rtl ? 1 - fraction : fraction)*60;
            const x = opts.vertical ? 112 : 100+offset, y = opts.vertical ? 80+offset : 92;
            return {x,y,node:(fraction<0 || fraction>=1 ? document.body : input).__id,screenX:x+90,screenY:y+150};
        };
        const send = (phase, fraction) => {
            const {x,y,node,screenX,screenY} = point(fraction);
            if (opts.touch) {
                const text = JSON.stringify({phase,id:7,node,x,y,screenX,screenY,pressure:0.4,
                    primary:true,mouse:phase==="move",tap:!!opts.tap});
                if (phase==="down") __trust.touchPrepare(text);
                __trust.touchInput(text);
            } else if (phase==="move") __trust.hover(node,x,y,screenX,screenY,0,false,true);
            else __trust.pointerButton(node,phase==="down",x,y,screenX,screenY,0,0);
        };
        send('down',positions[0]);
        for (const pos of positions.slice(1)) {
            send('move',pos);
            if(!opts.mutate) check(input.checked === !!opts.checked, label+' preview changed checkedness');
        }
        send(opts.cancel ? 'cancel' : 'up',positions.at(-1));
        if (__trust.pointerClickPending()) __trust.click(document.__id);
        check(input.checked===state && seen.join()===events,label+' checked='+input.checked+' events='+seen);
        input.remove();
    }
    const change='click,mouse,input,change', touch='click,touch,input,change';
    const far=[0.15,0.5,0.85,1.5], back=[0.15,0.5,0.85,0.5,0.15];
    drag('on',far,true,change);
    drag('off',[0.85,0.5,0.15,-0.5],false,change,{checked:true});
    drag('return',back,false,'');
    drag('short',[0.15,0.30,0.15],true,change);
    drag('away',[0.15,-0.5],false,'');
    drag('track only',[0.85,1.9],false,'');
    drag('disabled',far,false,'',{disabled:true});
    drag('no appearance',far,false,'',{css:'appearance:none'});
    drag('cancel click',far,false,'click,mouse',{prevent:true});
    drag('rtl',far,true,change,{rtl:true});
    drag('vertical',far,true,change,{vertical:true});
    drag('vertical rtl',far,true,change,{vertical:true,rtl:true});
    drag('touch',far,true,touch,{touch:true});
    drag('touch cancel',far,false,'',{touch:true,cancel:true});
    drag('touch return',back,false,'',{touch:true,tap:true});
    drag('touch tap',[0.15],true,touch,{touch:true,tap:true});
    drag('script checked',far,true,'',{mutate:i=>i.checked=true});
    for (const mutate of [
        i=>i.disabled=true, i=>i.switch=false, i=>i.type='radio',
        i=>{ i.checked=true; i.checked=false; },
        i=>{ i.disabled=true; i.disabled=false; },
        i=>{ i.switch=false; i.switch=true; },
        i=>{ i.type='radio'; i.type='checkbox'; },
        i=>{ field.disabled=true; field.disabled=false; },
    ]) drag(mutate.toString(),far,false,'',{mutate});
    drag('ordinary release after stop',[0.15,0.5,0.85],true,change,{mutate:i=>i.switch=false});
    drag('unrelated state',far,true,change,{mutate:i=>i.indeterminate=true});
    return 'switch-input-ok';
})()
