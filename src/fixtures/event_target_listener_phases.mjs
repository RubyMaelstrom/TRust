// DOM #concept-event-dispatch, #concept-event-path-append and #concept-event-listener-inner-invoke.
(() => {
    const cases = [];
    function scenario(name, run, want) {
        const actual = run();
        cases.push({name, actual, want, pass: actual === want});
    }
    function element() {
        const el = document.createElement('button');
        document.body.appendChild(el);
        return el;
    }
    scenario('nonbubbling composed host without capture listener', () => {
        const host=document.createElement('div'), leaf=document.createElement('button'), log=[];
        document.body.appendChild(host);
        host.attachShadow({mode:'open'}).appendChild(leaf);
        host.addEventListener('observed',e=>log.push('host'+e.eventPhase));
        leaf.dispatchEvent(new Event('observed',{composed:true}));
        return log.join(',');
    },'host2');
    for (const bubbles of [false, true]) {
        scenario('target capture before bubble and fresh snapshots '+bubbles, () => {
            const el = element(), log = [];
            const add = (text, capture) => el.addEventListener('probe', e => log.push(text+e.eventPhase), capture);
            add('regular', false);
            const removed = () => log.push('removed');
            el.addEventListener('probe', removed);
            el.addEventListener('probe', e => {
                log.push('capture'+e.eventPhase);
                el.removeEventListener('probe', removed);
                add('late', false);
                add('latecapture', true);
            }, {capture:true,once:true});
            add('cap2', true);
            el.dispatchEvent(new Event('probe',{bubbles}));
            return log.join(',');
        }, 'capture2,cap22,regular2,late2');
    }
    for (const immediate of [false, true]) {
        scenario('target capture stop '+immediate, () => {
            const el = element(), log = [];
            el.addEventListener('probe', () => log.push('ordinary'));
            el.addEventListener('probe', e => {
                log.push('first');
                if (immediate) e.stopImmediatePropagation();
                else e.stopPropagation();
            },true);
            el.addEventListener('probe', () => log.push('second'),true);
            el.dispatchEvent(new Event('probe',{bubbles:true}));
            return log.join(',');
        }, immediate ? 'first' : 'first,second');
    }
    scenario('flat standalone EventTarget',() => {
        const t = new EventTarget(), log = [];
        t.addEventListener('flat', e => log.push('noncapture'+e.eventPhase));
        t.addEventListener('flat', e => log.push('capture'+e.eventPhase),true);
        t.dispatchEvent(new Event('flat'));
        return log.join(',');
    }, 'capture2,noncapture2');
    for (const bubbles of [false,true]) {
        scenario('composed nested roots '+bubbles,() => {
            const outer=document.createElement('div'), inner=document.createElement('div');
            const leaf=document.createElement('button'), log=[];
            document.body.appendChild(outer);
            outer.attachShadow({mode:'open'}).appendChild(inner);
            inner.attachShadow({mode:'closed'}).appendChild(leaf);
            const listeners = (node,name) => {
                for (const capture of [false,true]) {
                    node.addEventListener('nested',e=>log.push(name+(capture?'c':'b')+e.eventPhase+
                        (e.currentTarget===node&&e.target===(name==='body'?outer:node)?'':'!')),capture);
                }
            };
            listeners(outer,'outer');listeners(inner,'inner');listeners(leaf,'leaf');listeners(document.body,'body');
            leaf.dispatchEvent(new Event('nested',{composed:true,bubbles}));
            return log.join(',');
        }, 'bodyc1,outerc2,innerc2,leafc2,leafb2,innerb2,outerb2'+(bubbles?',bodyb3':''));
    }
    scenario('dispatch snapshots use internal operations', () => {
        const t = new EventTarget(), ev = new Event('isolated');
        let registered = 0, observed = 0;
        t.addEventListener('isolated', () => registered++);
        t.addEventListener('isolated', () => registered++, true);
        const push = Array.prototype.push, slice = Array.prototype.slice;
        const iterator = Array.prototype[Symbol.iterator];
        const species = Object.getOwnPropertyDescriptor(Array, Symbol.species);
        try {
            Array.prototype.push = function(...args) { observed++; return Reflect.apply(push, this, args); };
            Array.prototype.slice = function(...args) { observed++; return Reflect.apply(slice, this, args); };
            Array.prototype[Symbol.iterator] = function() { observed++; return Reflect.apply(iterator, this, []); };
            Object.defineProperty(Array, Symbol.species, {configurable:true, get() { observed++; return Array; }});
            t.dispatchEvent(ev);
        } finally {
            Array.prototype.push = push;
            Array.prototype.slice = slice;
            Array.prototype[Symbol.iterator] = iterator;
            Object.defineProperty(Array, Symbol.species, species);
        }
        return registered + ',' + observed;
    }, '2,0');
    scenario('path appends ignore inherited descriptor fields', () => {
        const target = new EventTarget(), ev = new Event('descriptor', {bubbles:true});
        let callbacks = 0, reads = 0;
        target.addEventListener('descriptor', () => callbacks++);
        try {
            Object.defineProperty(Object.prototype, 'get', {configurable:true, get() { reads++; }});
            target.dispatchEvent(ev);
        } finally { delete Object.prototype.get; }
        target.dispatchEvent(ev);
        return callbacks + ',' + reads;
    }, '2,0');
    scenario('empty listener list ignores inherited counters', () => {
        const target = new EventTarget(), ev = new Event('empty', {bubbles:true});
        let reads = 0;
        try {
            Object.defineProperty(Array.prototype, 'capN', {configurable:true, get() { reads++; return 0; }});
            target.dispatchEvent(ev);
        } finally { delete Array.prototype.capN; }
        return String(reads);
    }, '0');
    scenario('exposed parent accessor does not set event path', () => {
        const target=element(), ev=new Event('in-tree');
        let reads=0, included=false;
        Object.defineProperty(target,'parentNode',{configurable:true,get() { reads++; return null; }});
        target.addEventListener('in-tree',e=>{ included=e.composedPath().indexOf(document.body)>=0; });
        target.dispatchEvent(ev);
        return reads+','+included;
    },'0,true');
    for (const startsInShadow of [true,false]) {
        scenario('window.event retains original shadow membership '+startsInShadow, () => {
            const host=document.createElement('div'),target=element(),log=[];
            document.body.appendChild(host);const shadow=host.attachShadow({mode:'open'});
            if (startsInShadow) shadow.appendChild(target);
            target.addEventListener('moved', ev=>log.push(window.event===ev));
            target.addEventListener('moved',ev=>{
                log.push(window.event===ev);
                (startsInShadow ? document.body : shadow).appendChild(target);
            },true);
            target.dispatchEvent(new Event('moved'));
            return log.join(',');
        }, startsInShadow ? 'false,false' : 'true,true');
    }
    scenario('closed root as original target', () => {
        const host = document.createElement('div');
        document.body.appendChild(host);
        const shadow = host.attachShadow({mode:'closed'});
        let observed = '';
        host.addEventListener('host', e => {
            observed = [e.eventPhase, e.target === host, e.composedPath().includes(shadow)].join(',');
        });
        shadow.dispatchEvent(new Event('host',{composed:true}));
        return observed;
    },'2,true,false');
    scenario('inert document has no event parent', () => {
        const doc = document.implementation.createHTMLDocument('detached');
        let seen = 0, containsWindow = false;
        window.addEventListener('detached-probe', () => seen++, {once:true});
        doc.addEventListener('detached-probe', e => { containsWindow = e.composedPath().includes(window); });
        doc.dispatchEvent(new Event('detached-probe',{bubbles:true}));
        return [seen,containsWindow].join(',');
    },'0,false');
    scenario('dispatch does not invoke public Map getter', () => {
        const t=new EventTarget(),e=new Event('private-registry');
        let runs=0,reads=0;
        t.addEventListener('private-registry',()=>runs++);
        const get=Map.prototype.get;
        try {
            Map.prototype.get=function(key) {
                if(key==='private-registry') reads++;
                return Reflect.apply(get,this,[key]);
            };
            t.dispatchEvent(e);
        } finally { Map.prototype.get=get; }
        return runs+','+reads;
    },'1,0');
    for (const bubbles of [true,false]) for (const stop of [true,false]) {
        scenario('postdispatch shadow target '+bubbles+' stop '+stop, () => {
            const a=document.createElement('div'), b=document.createElement('div');
            document.body.append(a,b);
            const inner=document.createElement('span'), other=document.createElement('span');
            a.attachShadow({mode:'open'}).appendChild(inner);
            b.attachShadow({mode:'closed'}).appendChild(other);
            if (stop) inner.addEventListener('after',e=>e.stopPropagation(),true);
            const e=new MouseEvent('after',{composed:true,bubbles,relatedTarget:other});
            inner.dispatchEvent(e);
            return [e.target===a,e.relatedTarget===b,e.currentTarget===null,e.eventPhase].join(',');
        },'true,true,true,0');
    }
    scenario('cleanup decides shadow membership before dispatch', () => {
        const h=document.createElement('div'),target=element();document.body.appendChild(h);
        const shadow=h.attachShadow({mode:'open'});
        target.addEventListener('later',()=>shadow.appendChild(target),true);
        const ev=new Event('later');target.dispatchEvent(ev);
        return String(ev.target===target);
    },'true');
    return JSON.stringify(cases.filter(entry => !entry.pass));
})()
