// DOM a2331a45 #concept-event-dispatch / #concept-event-listener-inner-invoke.
// Flat worker EventTargets still have two at-target listener invocations.
(function () {
    const check=(ok,text)=>{if(!ok)throw Error(text);};
    const throws=(name,fn)=>{let error;try{fn();}catch(e){error=e;}check(error&&error.name===name,'expected '+name);};
    for (const C of [Event,MessageEvent,ErrorEvent,CustomEvent]) {
        throws('TypeError',()=>C('without-new'));
        throws('TypeError',()=>new C());
        throws('TypeError',()=>new C(Symbol()));
        const event=new C('ready');
        check(event instanceof Event && event.constructor===C && C.length===1,'event construction');
    }
    check(!(new CustomEvent('x') instanceof MessageEvent),'CustomEvent inherits Event directly');
    throws('TypeError',()=>Event.prototype.preventDefault.call({}));
    throws('TypeError',()=>new Event('x',1));
    // DOM #interface-customevent and #concept-event-initialize.
    const detail = {data:1}, readsInOrder = [];
    const custom = new CustomEvent('custom', {
        get bubbles(){readsInOrder.push(1);return true},
        get cancelable(){readsInOrder.push(2);return true},
        get composed(){readsInOrder.push(3);return true},
        get detail(){readsInOrder.push(4);return detail}
    });
    const getDetail = Object.getOwnPropertyDescriptor(CustomEvent.prototype, 'detail');
    check(readsInOrder.join()==='1,2,3,4' && getDetail.get.call(custom)===detail &&
        !getDetail.set && !Object.hasOwn(custom,'detail'),'ordered detail conversion and prototype');
    throws('TypeError',()=>getDetail.get.call(new Event('custom')));
    throws('TypeError',()=>CustomEvent.prototype.initCustomEvent.call({},'bad'));
    throws('TypeError',()=>custom.initCustomEvent());
    const sink = new EventTarget();
    sink.addEventListener('custom',e=>{e.preventDefault();e.initCustomEvent('ignored');});
    check(!sink.dispatchEvent(custom) && custom.type==='custom' && custom.detail===detail,'dispatch guard');
    custom.initCustomEvent('again',false,false);
    check(custom.type==='again' && custom.composed && !custom.cancelable && !custom.defaultPrevented &&
        custom.target===null && custom.detail===null,'reinitialize while retaining composed');
    check(Object.getOwnPropertyDescriptor(custom,'isTrusted').get===
        Object.getOwnPropertyDescriptor(new Event('x'),'isTrusted').get,'shared trust getter');
    for(const method of ['addEventListener','removeEventListener']) {
        throws('TypeError',()=>sink[method]('x'));
        throws('TypeError',()=>sink[method].call(false,'x',null));
        sink[method].call(null,'x',null);
    }
    for(const signal of [null,false,{},Object.create(AbortSignal.prototype)]) {
        throws('TypeError',()=>sink.addEventListener('x',null,{signal}));
    }
    // Abort algorithms run before public listeners. Removing the first
    // registration must not leave an abort step that removes its successor.
    const ac=new AbortController(), calls=[];
    const observe=()=>calls.push('event');
    ac.signal.onabort=()=>sink.dispatchEvent(new Event('ping'));
    ac.signal.addEventListener=()=>{throw Error('overridden add')};
    Object.defineProperty(ac.signal,'aborted',{get(){throw Error('overridden aborted')}});
    sink.addEventListener('ping',observe,{signal:ac.signal});
    ac.abort();
    sink.addEventListener('ping',observe,{signal:ac.signal});
    sink.dispatchEvent(new Event('ping'));
    check(!calls.length,'abort ordering and already aborted');
    const ac2=new AbortController();
    sink.addEventListener('ping',observe,{signal:ac2.signal});
    sink.removeEventListener('ping',observe);
    sink.addEventListener('ping',observe);
    ac2.abort();
    sink.dispatchEvent(new Event('ping'));
    check(calls.length===1,'only the original listener removed');
    // Reentrant options conversions can populate a previously empty
    // target. The outer operation must use the updated listener list.
    const fresh = new EventTarget(), order = [];
    fresh.addEventListener("q",()=>order.push(2),{
        get capture(){ fresh.addEventListener("q",()=>order.push(1)); return false; }
    });
    fresh.dispatchEvent(new Event("q"));
    check(order.join()==="1,2","reentrant registration");
    const other = new EventTarget(), gone = ()=>order.push(3);
    other.removeEventListener("q",gone,{
        get capture(){ other.addEventListener("q",gone); return false; }
    });
    other.dispatchEvent(new Event("q"));
    check(order.join()==="1,2","reentrant removal");
    const target=new EventTarget(), log=[];
    const event=new Event('test',{bubbles:true,cancelable:true,composed:true});
    const handler=e=>{log.push('normal');e.preventDefault();};
    target.addEventListener('test',handler);
    target.addEventListener('test',handler); // Duplicate is ignored.
    target.addEventListener('test',e=>{
        log.push('capture');check(e.eventPhase===2 && e.currentTarget===target && e.target===target,'at target');
        check(e.composedPath().join()===String(target),'flat path');
        throws('InvalidStateError',()=>target.dispatchEvent(e));
        target.addEventListener('test',()=>log.push('added'),{once:true});
    },{capture:true,once:true});
    check(!target.dispatchEvent(event) && log.join()==='capture,normal,added','phase ordering and cancelation');
    check(event.defaultPrevented && !event.returnValue && event.composed && event.target===target &&
        event.currentTarget===null && event.eventPhase===0 && event.composedPath().length===0,'post-dispatch state');
    event.initEvent('passive',false,true);
    target.addEventListener('passive',e=>{e.preventDefault();e.returnValue=false;},{passive:true});
    check(target.dispatchEvent(event) && !event.defaultPrevented,'passive listener cannot cancel');
    let immediate=0;
    target.addEventListener('stop',e=>{immediate++;e.stopImmediatePropagation();},{once:true});
    target.addEventListener('stop',()=>immediate++);
    const stopped=new Event('stop');target.dispatchEvent(stopped);check(immediate===1,'immediate stop');
    target.dispatchEvent(stopped);check(immediate===2 && !stopped.cancelBubble,'stop flags reset and once listener removed');
    throws('TypeError',()=>target.dispatchEvent({type:'test'}));
    throws('TypeError',()=>EventTarget.prototype.dispatchEvent.call({},new Event('x')));
    throws('TypeError',()=>target.addEventListener(Symbol(),null));
    throws('TypeError',()=>target.addEventListener('x',1));
    let reads=0, objectCalls=0;
    const objectListener={get handleEvent(){reads++;return function(){check(this===objectListener,'callback receiver');objectCalls++;};}};
    target.addEventListener('object',objectListener,1);
    check(reads===0,'callback interface conversion does not read handleEvent');
    target.dispatchEvent(new Event('object'));
    target.removeEventListener('object',objectListener,1);
    target.dispatchEvent(new Event('object'));
    check(reads===1 && objectCalls===1,'late callback lookup and primitive capture option');
    let afterError=false, diagnosticReads=0;
    const thrown={
        get message(){diagnosticReads++;throw Error('formatting message');},
        get stack(){diagnosticReads++;throw Error('formatting stack');}
    };
    target.addEventListener('error-report',()=>{throw thrown;},{once:true});
    target.addEventListener('error-report',()=>{afterError=true;},{once:true});
    target.dispatchEvent(new Event('error-report'));
    // HTML #report-an-exception: the exception is reported without running
    // author getters, and later listeners still run.
    check(afterError,'later listener still runs');
    check(__wkr.takeErrors().includes('Uncaught [object]'),'owner receives safe error text');
    check(__wkr.takeConsole().includes('error-report handler: [object]'),'console reuses the extracted diagnostic');
    check(diagnosticReads===0,'reporting an arbitrary object does not run its getters');
    const dateNow=Date.now;
    Date.now=()=>-1000000;
    let timed;try{timed=new Event('timed');}finally{Date.now=dateNow;}
    check(timed.timeStamp>=0 && timed.timeStamp<=performance.now(),'monotonic relative event timestamp');
    const immutable=Object.getOwnPropertyDescriptor(timed,'isTrusted');
    check(!immutable.configurable && !immutable.set && !timed.isTrusted,'unforgeable trust');
    return 'worker-events-ok';
})();
