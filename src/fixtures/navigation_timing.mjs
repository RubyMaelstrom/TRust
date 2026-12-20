(function () {
    function check(value, message) { if (!value) throw Error(message); }
    function throws(C, callback) {
        try { callback(); } catch (error) { check(error instanceof C, 'exception type'); return; }
        throw Error('expected exception');
    }
    const entry = performance.getEntriesByType('navigation')[0];
    check(entry && performance.getEntriesByType('navigation').length === 1, 'one navigation');
    check(entry instanceof PerformanceNavigationTiming && entry instanceof PerformanceResourceTiming &&
        entry instanceof PerformanceEntry, 'navigation inheritance');
    check(entry.name === location.href && entry.entryType === 'navigation' && entry.startTime === 0, 'entry identity');
    check(entry.type === 'reload' && performance.navigation.type === 1, 'native navigation type');
    const nav = performance.navigation;
    check(nav instanceof PerformanceNavigation && nav === performance.navigation &&
        Object.prototype.toString.call(nav) === '[object PerformanceNavigation]', 'legacy navigation interface');
    throws(TypeError, () => new PerformanceNavigation());
    throws(TypeError, () => new PerformanceTimingConfidence());
    for (const [key,value] of [['TYPE_NAVIGATE',0],['TYPE_RELOAD',1],['TYPE_BACK_FORWARD',2],['TYPE_RESERVED',255]]) {
        for (const target of [PerformanceNavigation,PerformanceNavigation.prototype]) {
            const d = Object.getOwnPropertyDescriptor(target,key);
            check(d && d.enumerable && !d.configurable && !d.writable && d.value === value && nav[key] === value,
                'legacy navigation constant '+key);
        }
    }
    check(nav.type === nav.TYPE_RELOAD && nav.redirectCount === 0 &&
        JSON.stringify(nav) === '{"type":1,"redirectCount":0}', 'legacy navigation values');
    for (const [proto,keys] of [[Performance.prototype,['navigation']],
        [PerformanceNavigation.prototype,['type','redirectCount']],
        [PerformanceNavigationTiming.prototype,['confidence']],
        [PerformanceTimingConfidence.prototype,['randomizedTriggerRate','value']]]) {
        for (const name of keys) {
            const d = Object.getOwnPropertyDescriptor(proto,name);
            check(d.get.name === 'get '+name && d.get.length === 0 && d.set === undefined &&
                d.enumerable && d.configurable, 'navigation getter '+name);
            throws(TypeError, () => d.get.call({}));
        }
    }
    throws(TypeError, () => PerformanceNavigation.prototype.toJSON.call(new Proxy(nav,{})));
    throws(TypeError, () => PerformanceTimingConfidence.prototype.toJSON.call(entry));
    Object.defineProperty(nav,'type',{get(){throw Error('author navigation getter')},configurable:true});
    check(nav.toJSON().type === 1, 'legacy navigation JSON bypasses own properties');
    delete nav.type;
    check(entry.confidence === null && entry.toJSON().confidence === null, 'no confidence while parsing');
    check(entry.workerRouterEvaluationStart === 0 && entry.workerCacheLookupStart === 0 &&
        entry.workerMatchedRouterSource === '' && entry.workerFinalRouterSource === '', 'no route for navigation');
    check(entry.duration === 0 && entry.loadEventEnd === 0 && entry.domInteractive === 0, 'unfinished lifecycle');
    check(entry.responseEnd > 0 && entry.responseEnd <= performance.now(), 'native response precedes script');
    check(entry.encodedBodySize === 24 && entry.decodedBodySize === 48 && entry.transferSize === 324, 'byte counts');
    check(entry.contentType === 'text/html' && entry.nextHopProtocol === 'http/1.1' && entry.responseStatus === 200, 'transport metadata');
    check(entry.secureConnectionStart === 0, 'HTTP has no TLS handshake');
    const legacy = performance.timing;
    const legacyNames = ['navigationStart','unloadEventStart','unloadEventEnd','redirectStart','redirectEnd',
        'fetchStart','domainLookupStart','domainLookupEnd','connectStart','connectEnd','secureConnectionStart',
        'requestStart','responseStart','responseEnd','domLoading','domInteractive',
        'domContentLoadedEventStart','domContentLoadedEventEnd','domComplete','loadEventStart','loadEventEnd'];
    check(legacy instanceof PerformanceTiming && legacy.constructor === PerformanceTiming &&
        Object.getPrototypeOf(PerformanceTiming.prototype) === Object.prototype &&
        Object.prototype.toString.call(legacy) === '[object PerformanceTiming]', 'legacy timing interface');
    check(performance.timing === legacy && !Object.hasOwn(performance,'timing') &&
        Object.keys(legacy).length === 0, 'legacy timing SameObject and prototype attributes');
    throws(TypeError, () => new PerformanceTiming());
    throws(TypeError, () => PerformanceTiming());
    const timingGetter = Object.getOwnPropertyDescriptor(Performance.prototype,'timing');
    check(timingGetter.enumerable && timingGetter.configurable && timingGetter.set === undefined,
        'performance.timing readonly IDL attribute');
    throws(TypeError, () => timingGetter.get.call({}));
    for (const name of legacyNames) {
        const d=Object.getOwnPropertyDescriptor(PerformanceTiming.prototype,name);
        check(d.get.name==='get '+name && d.get.length===0 && d.set===undefined &&
            d.enumerable && d.configurable,'legacy IDL getter '+name);
        check(Number.isInteger(legacy[name]) && legacy[name]>=0,'legacy unsigned timestamp '+name);
        throws(TypeError, () => d.get.call({}));
        throws(TypeError, () => d.get.call(new Proxy(legacy,{})));
    }
    throws(TypeError, () => PerformanceTiming.prototype.toJSON.call({}));
    const legacyJson = legacy.toJSON(), legacyStart = legacy.navigationStart;
    check(Object.keys(legacyJson).join() === legacyNames.join(), 'legacy default JSON IDL order');
    legacy.navigationStart = 0;
    check(legacy.navigationStart === legacyStart,'legacy timestamps are readonly');
    Object.defineProperty(legacy,'navigationStart',{get(){throw Error('author timing getter')},configurable:true});
    legacy.extra='author value';
    check(legacy.toJSON().navigationStart === legacyStart && !('extra' in legacy.toJSON()),
        'default JSON uses IDL getters and ignores author properties');
    delete legacy.navigationStart; delete legacy.extra;
    for (const C of [PerformanceEntry, PerformanceResourceTiming, PerformanceNavigationTiming]) throws(TypeError, () => new C());
    const startGetter = Object.getOwnPropertyDescriptor(PerformanceResourceTiming.prototype, 'requestStart').get;
    for (const name of ['unloadEventStart','unloadEventEnd','domInteractive','domContentLoadedEventStart',
        'domContentLoadedEventEnd','domComplete','loadEventStart','loadEventEnd','redirectCount','criticalCHRestart']) {
        const d=Object.getOwnPropertyDescriptor(PerformanceNavigationTiming.prototype,name);
        check(d.get.name==='get '+name && d.get.length===0 && d.set===undefined &&
            d.enumerable && d.configurable,'navigation IDL getter '+name);
    }
    throws(TypeError, () => startGetter.call({}));
    throws(TypeError, () => startGetter.call(new PerformanceMark('not-resource')));
    throws(TypeError, () => startGetter.call(new Proxy(entry, {})));
    check(Object.keys(PerformanceEntry.prototype.toJSON.call(entry)).sort().join(',') ===
        'duration,entryType,name,navigationId,startTime', 'base JSON has only base IDL fields');
    const json = entry.toJSON();
    check(json.navigationId === entry.navigationId && json.navigationId === performance.mark('after-nav').navigationId,
        'navigation ID available before loadEventEnd');
    performance.clearMarks('after-nav');
    check(json.loadEventEnd === 0 && json.responseEnd === entry.responseEnd && json.type === 'reload', 'derived JSON');
    check(Object.keys(json).slice(-13).join(',')==='unloadEventStart,unloadEventEnd,domInteractive,domContentLoadedEventStart,'+
        'domContentLoadedEventEnd,domComplete,loadEventStart,loadEventEnd,type,redirectCount,criticalCHRestart,notRestoredReasons,confidence','navigation IDL JSON order');
    const name = entry.name; entry.name = 'overwritten'; check(entry.name === name, 'readonly attribute');
    const nowBefore = performance.now(), event = new Event('original-clock-test'), nowAfter = performance.now();
    check(event.timeStamp >= nowBefore && event.timeStamp <= nowAfter, 'event clock origin');
    const savedFloor = Math.floor;
    try { Math.floor = () => { throw Error('author Math.floor'); }; check(performance.now() >= nowAfter, 'captured clock intrinsic'); }
    finally { Math.floor = savedFloor; }
    performance.mark('original-marker'); performance.clearMarks(); performance.clearMeasures();
    check(performance.getEntries()[0] === entry, 'User Timing clear preserves navigation');
    globalThis.navigationTimingLog = [];
    const observer = new PerformanceObserver(list => {
        check(list.getEntries().length === 1 && list.getEntries()[0] === entry, 'navigation observer identity');
        check(entry.duration === entry.loadEventEnd && entry.loadEventEnd > 0, 'observer after load');
        navigationTimingLog.push('observer'); observer.disconnect();
    });
    observer.observe({type: 'navigation'});
    const buffered = new PerformanceObserver(() => { throw Error('drained observer callback'); });
    buffered.observe({type: 'navigation', buffered: true});
    check(buffered.takeRecords()[0] === entry, 'buffered navigation available before load'); buffered.disconnect();
    document.dispatchEvent(new Event('DOMContentLoaded'));
    dispatchEvent(new Event('load'));
    check(entry.domContentLoadedEventStart === 0 && entry.loadEventEnd === 0, 'synthetic events cannot finish navigation');
    document.addEventListener('DOMContentLoaded', () => {
        check(document.readyState === 'interactive' && entry.domInteractive > 0, 'DOM readiness boundary');
        const random = Math.random;
        let confidence;
        try {
            Math.random = () => { throw Error('author random'); };
            confidence = entry.confidence;
        } finally { Math.random = random; }
        check(confidence instanceof PerformanceTimingConfidence && confidence === entry.confidence &&
            entry.toJSON().confidence === confidence && json.confidence === null, 'confidence snapshot');
        const record = confidence.toJSON();
        check(record.randomizedTriggerRate >= 0 && record.randomizedTriggerRate < 1 &&
            (record.value === 'low' || record.value === 'high') &&
            Object.keys(record).join() === 'randomizedTriggerRate,value', 'timing confidence');
        record.value = 'overwritten';
        check(JSON.parse(JSON.stringify(entry)).confidence.value === confidence.value &&
            confidence.value !== record.value, 'stable confidence after JSON write');
        check(entry.domContentLoadedEventStart >= entry.domInteractive && entry.domContentLoadedEventEnd === 0, 'DOM dispatch boundary');
        navigationTimingLog.push('dom');
    });
    addEventListener('load', function (event) {
        check(event.target === document && event.currentTarget === window && this === window, 'Window load identity');
        check(document.readyState === 'complete' && entry.domComplete >= entry.domContentLoadedEventEnd, 'complete readiness');
        check(entry.loadEventStart >= entry.domComplete && entry.loadEventEnd === 0, 'load dispatch boundary');
        navigationTimingLog.push('load');
    });
    globalThis.navigationTimingFinish = () => {
        check(entry.loadEventEnd >= entry.loadEventStart && entry.duration === entry.loadEventEnd, 'final duration');
        check(entry.toJSON().loadEventEnd === entry.loadEventEnd, 'JSON reads live entry');
        check(Math.abs(performance.timeOrigin + entry.responseEnd - performance.timing.responseEnd) < 1.1, 'legacy epoch coherence');
        check(performance.timing === legacy && legacyJson.loadEventEnd === 0 && legacy.loadEventEnd > 0 &&
            legacy.toJSON().loadEventEnd === legacy.loadEventEnd,'live legacy object, independent JSON snapshot');
        check(navigationTimingLog.join(',') === 'dom,load,observer', 'observer task order');
        check(performance.getEntriesByName(location.href, 'navigation')[0] === entry, 'name lookup');
        return 'navigation-timing-ok';
    };
})();
