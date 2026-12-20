(() => {
    const check = (ok, name) => { if (!ok) throw new Error(name); };
    const types = PerformanceObserver.supportedEntryTypes;
    check(Object.isFrozen(types) && types.includes('element'), 'Window observer support');
    const node = document.createElement('p');
    document.body.append(node);
    const attr = Object.getOwnPropertyDescriptor(Element.prototype,'elementTiming');
    check(attr.configurable && attr.enumerable && node.elementTiming === '', 'reflection default');
    node.setAttributeNS('urn:example','elementtiming','shadow');
    node.elementTiming = 'Header';
    check(node.getAttributeNS(null,'elementtiming') === 'Header' && node.elementTiming === 'Header', 'null namespace');
    const changes=[];
    customElements.define('timed-card', class extends HTMLElement {
        static get observedAttributes() {return ['elementtiming'];}
        attributeChangedCallback(name, a, b) { changes.push(b); }
    });
    document.createElement('timed-card').elementTiming = null;
    check(changes[0] === 'null','custom element reactions');
    const data = 'data:image/png;base64,' + 'A'.repeat(130);
    const origin = performance.timeOrigin;
    const record = (rows) => __trust.recordElementTiming(rows,origin+80,document.__id);
    const observer = new PerformanceObserver(()=>{});
    observer.observe({type:'element'});
    const row = [node.__id,'snapshot','Header','',0,0,0,10,20,15.25,30];
    record([row]);
    const [entry] = observer.takeRecords();
    check(entry instanceof PerformanceElementTiming && entry instanceof PerformanceEntry, 'interface');
    check(Object.prototype.toString.call(entry)==='[object PerformanceElementTiming]','class string');
    check(entry.name==='text-paint' && entry.duration===0 && entry.entryType==='element','entry type');
    check(Math.abs(entry.renderTime-80)<0.11 && entry.renderTime===entry.startTime &&
        entry.paintTime===entry.startTime && entry.presentationTime===null,'timestamps');
    check(entry.loadTime===0 && entry.naturalWidth===0 && entry.naturalHeight===0 && entry.url==='','text fields');
    const rect=entry.intersectionRect;
    check(rect instanceof DOMRectReadOnly && !(rect instanceof DOMRect) && rect.right===25.25 && rect.top===20, 'rectangle');
    node.elementTiming='new';node.id='changed';
    check(entry.element===node && entry.id==='snapshot' && entry.identifier==='Header','snapshot fields');
    check(performance.getEntriesByType('element').length===0 &&
        performance.getEntriesByName(entry.name).length===0 && !performance.getEntries().includes(entry), 'observer only');
    Object.defineProperty(entry,'identifier',{get(){throw Error('page getter');}});
    const json = entry.toJSON();
    check(!('element' in json) && json.identifier==='Header' && json.intersectionRect===rect &&
        json.navigationId===entry.navigationId && json.presentationTime===null, 'default JSON');
    const get=Object.getOwnPropertyDescriptor(PerformanceElementTiming.prototype,'element').get;
    let errors=0;
    for (const attempt of [()=>new PerformanceElementTiming(),()=>attr.get.call({}),
        ()=>get.call(performance.mark('wrong')),()=>PerformanceElementTiming.prototype.toJSON.call({})]) {
        try {attempt()} catch(e){if(e instanceof TypeError) errors++;}
    }
    check(errors===4,'brand checks');
    const image=document.createElement('img');document.body.append(image);
    record([[image.__id,'image','Photo',data.slice(0,100),origin+20,32,24,0,0,1,1]]);
    const [photo]=observer.takeRecords();
    check(photo.name==='image-paint' && photo.element===image && photo.url===data.slice(0,100),'reported URL');
    check(Math.abs(photo.loadTime-20)<0.11 && photo.naturalWidth===32 && photo.naturalHeight===24, 'image fields');
    node.remove();
    check(get.call(entry)===null,'removed');
    const host=document.createElement('div');document.body.append(host);
    host.attachShadow({mode:'open'}).append(node);
    check(get.call(entry)===null,'shadow tree');
    document.body.append(node);
    check(get.call(entry)===node,'reconnected');
    observer.disconnect();
    const buffered = new PerformanceObserver(()=>{});
    buffered.observe({type:'element',buffered:true});
    const seen=buffered.takeRecords();
    check(seen.length===2 && seen[0]===entry && seen[1]===photo,'buffered entries');
    buffered.disconnect();
    return 'element-ok';
})()
