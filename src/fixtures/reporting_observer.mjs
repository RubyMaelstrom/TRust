(() => {
    const host = typeof __wkr === "undefined" ? __trust : __wkr;
    function check(ok, label) { if (!ok) throw new Error(label); }
    function drain() {
        let n = 0;
        while (host.hasPlatformTask()) {
            if (++n > 320) throw new Error("reporting task loop");
            host.runPlatformTask();
        }
    }
    function send(number, type = "coep") {
        host.reportingNotification(type, JSON.stringify({
            body:{number}, type, url:"https://example.org/"
        }));
    }
    const seen = [];
    for (let n = 0; n <= 100; ++n) send(n);
    send(101, "other");
    const reads = [];
    let received = null;
    const first = new ReportingObserver(function(reports, observer) {
        received = [this === first, observer === first, reports.length,
            reports[0].body.number, reports[reports.length - 1].body.number].join();
        reports[0].body.number = -1;
    }, {
        get types() { reads.push("types"); return new Set(["coep"]); },
        get buffered() { reads.push("buffered"); return true; }
    });
    check(reads.join() === "buffered,types", "conversion order");
    first.observe();
    first.observe();
    check(!received && !first.takeRecords().length, "buffered replay must queue a task");
    drain();
    check(received === "true,true,100,1,100", "buffered record count " + received);
    first.disconnect();
    received = null;
    first.observe();
    drain();
    check(!received, "buffered only once");
    const second = new ReportingObserver(reports => seen.push(reports), {types:[], buffered:true});
    second.observe();
    drain();
    check(seen.length === 1 && seen[0].length === 101 && seen[0][0].body.number === 1,
        "independent report dictionaries and per-type limit");
    send(102);
    send(103);
    second.disconnect();
    send(104);
    const queued = first.takeRecords();
    check(queued.length === 3 && queued[2].body.number === 104, "takeRecords");
    check(!first.takeRecords().length && !received, "drain and defer");
    drain();
    check(!received && seen.length === 2 && seen[1].length === 2, "snapshot before disconnect");
    let errors = 0;
    for (const fn of [
        () => new ReportingObserver(null),
        () => new ReportingObserver(() => {}, 5),
        () => new ReportingObserver(() => {}, {types:"coep"}),
        () => new ReportingObserver(() => {}, {types:[Symbol()]}),
        () => ReportingObserver.prototype.observe.call({}),
        () => ReportingObserver.prototype.disconnect.call(null),
        () => ReportingObserver.prototype.takeRecords.call(first.constructor),
    ]) {
        try { fn(); } catch(e) { if (e.name === "TypeError") ++errors; }
    }
    check(errors === 7, "receiver and conversion failures " + errors);
    first.disconnect();
    return "ok";
})()
