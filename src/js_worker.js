// The engine's own (ECMAScript) globals, before any platform interface.
globalThis.__engine_global_names = Object.getOwnPropertyNames(globalThis);
(function () {
    var g = globalThis;
    var portAPI;
    const workerSlotOwn=Object.getOwnPropertyDescriptor;
    // Captured before author execution: incoming packets and platform-object
    // slots must survive author replacement of these intrinsics (HTML
    // StructuredDeserializeWithTransfer; private serialization records).
    const internalsApply=Reflect.apply, internalsWeakGet=WeakMap.prototype.get,
        internalsWeakSet=WeakMap.prototype.set, internalsCreate=Object.create;
    const workerJsonParse=JSON.parse;
    const bitmapTasks = [];
    // Internal slots of worker platform objects (shared with the platform
    // blocks): never author-visible properties of the objects themselves.
    const internalSlotMap = __platform_slots("internals", new WeakMap());
    function internalsFor(object) {
        let record = internalsApply(internalsWeakGet, internalSlotMap, [object]);
        if (record === undefined) {
            record = internalsCreate(null);
            if ((typeof object === "object" && object !== null) || typeof object === "function")
                internalsApply(internalsWeakSet, internalSlotMap, [object, record]);
        }
        return record;
    }
    // Tasks queued by the shared platform features (permissions, storage,
    // notifications): one FIFO selected by the worker event loop.
    const platformTasks = [];
    let indexedDBTasks = null, databaseTurn = false;
    var cfg = g.__worker_cfg || { id: 0, name: "", type: "classic", url: "about:blank", language: "en-US", languages: ["en-US", "en"], hwc: 8 };
    function errStr(where, e) {
        try { return where + ": " + ((e && e.message) || e) + (e && e.stack ? "\n" + e.stack : ""); }
        catch (_) { return where + ": exception could not be formatted"; }
    }

    // --- the real-time event-loop core (driven by the Rust worker thread) ---
    var WK = {
        timers: [], ids: new Set(), nextId: 1, nowMs: 0, clockAt: null, activeNesting: 0, errors: [],
        now: function () { return this.nowMs; },
        // The loop sets the clock when a task starts; currentTime() adds the
        // time the task has run since, so a timer started mid-task waits its
        // whole timeout (HTML #timer-initialisation-steps "startTime").
        advanceClock: function (now) { this.nowMs = Math.max(this.nowMs, now); this.clockAt = perfClock(); },
        nextDeadline: function () {
            var min = null;
            for (var i = 0; i < this.timers.length; i++) { var a = this.timers[i].at; if (min === null || a < min) min = a; }
            return min;
        },
        tick: function (realNow) {
            this.nowMs = realNow;
            // HTML's event loop runs one timer task and then performs a
            // microtask checkpoint before selecting the next task. Returning
            // after the oldest due timer lets the Rust loop preserve that
            // boundary instead of batching every due timer into one task.
            var due = null;
            for (var i = 0; i < this.timers.length; i++) {
                var candidate = this.timers[i];
                if (candidate.at <= this.nowMs && (!due || candidate.at < due.at)) due = candidate;
            }
            if (!due) return false;
            this.timers.splice(this.timers.indexOf(due), 1);
            var previousNesting = this.activeNesting;
            this.activeNesting = due.nesting;
            try { due.fn.apply(g, due.args); } catch (e) { reportException(e); }
            finally { this.activeNesting = previousNesting; }
            if (due.interval && this.ids.has(due.id)) {
                addTimer(due.fn, due.timeout, due.args, true, due.id, due.nesting);
            } else {
                this.ids.delete(due.id);
            }
            return true;
        },
        message: function (s, shared) {
            var packet;
            try { packet = portAPI.deserialize(workerJsonParse(s), false, shared); }
            catch (e) {
                if (!cfg.shared) fireScope("messageerror", trustedScopeEvent(MessageEvent, "messageerror", {}));
                return;
            }
            if (cfg.shared) {
                // HTML #dom-sharedworker step "enqueue to the shared worker
                // manager" and #run-a-worker: each SharedWorker connection
                // delivers its entangled inside port in a connect event.
                var port = packet.ports[0];
                if (!port) return;
                fireScope("connect", trustedScopeEvent(MessageEvent, "connect", {
                    data: "", origin: "", ports: Object.freeze([port]), source: port
                }));
                return;
            }
            fireScope("message", trustedScopeEvent(MessageEvent, "message", {
                data: packet.data, origin: "", ports: Object.freeze(packet.ports)
            }));
        },
        installBindings(api) {
            portAPI = api;
            scopeAbortAPI = g.__abort_api;
            if (!cfg.worklet) installSharedWorkerMembers();
        },
        // The shared platform features' FIFO and, alternating with it, the
        // database tasks the host's Indexed Database coordinator queued here.
        hasPlatformTask: function () {
            return platformTasks.length > 0 || (indexedDBTasks !== null && indexedDBTasks.has());
        },
        runPlatformTask: function () {
            databaseTurn = !databaseTurn;
            if (databaseTurn && indexedDBTasks !== null && indexedDBTasks.has()) {
                try { indexedDBTasks.run(); } catch (e) { this.errors.push(errStr("Uncaught", e)); }
                return true;
            }
            if (!platformTasks.length) {
                if (indexedDBTasks === null || !indexedDBTasks.has()) return false;
                try { indexedDBTasks.run(); } catch (e) { this.errors.push(errStr("Uncaught", e)); }
                return true;
            }
            try { platformTasks.shift()(); } catch (e) { this.errors.push(errStr("Uncaught", e)); }
            return true;
        },
        hasBitmapTask: function () { return bitmapTasks.length > 0; },
        runBitmapTask: function () { if (!bitmapTasks.length) return false; bitmapTasks.shift()(); return true; },
        hasPortTask: function () { return portAPI.hasTask(); },
        runPortTask: function () { return portAPI.runTask(); },
        takeErrors: function () { var e = this.errors; this.errors = []; return e.join("\u001e"); },
        // Console lines for the owner's developer console, drained after each task.
        consoleLines: [],
        takeConsole: function () { var lines = this.consoleLines; this.consoleLines = []; return lines.join("\u001e"); },
        // HTML #notify-about-rejected-promises (the shared rejection block).
        notifyRejectedPromises: function (list) { if (rejectionAPI) rejectionAPI.notify(list); },
        // HostPromiseRejectionTracker "handle" on outstanding rejected promises.
        notifyHandledPromises: function (list) { if (rejectionAPI) rejectionAPI.notifyHandled(list); }
    };
    var rejectionAPI = null;
    var workerClosing = false;
    // The worker loop's control object stays private: the native host and the
    // shared platform blocks reach it through the host-rooted WeakMap keyed by
    // this WorkerGlobalScope, never through a global property.
    internalsApply(internalsWeakSet, __platform_slots("controls", new WeakMap()), [g, WK]);
    // WorkerGlobalScope has no print(); remove the engine's Test262 hook.
    delete g.print;
    // HTML Timers "timer initialization steps" apply to both Window and
    // WorkerGlobalScope: TimerHandler accepts a Function or a DOMString. Convert
    // string handlers when scheduled, then compile their classic script in the
    // worker realm when the timer task runs. Web IDL ToString rejects Symbols.
    // HTML #timer-initialisation-steps. The default Trusted Types
    // policy can rewrite a string before the separate CSP check. The
    // resulting callback is retained for every subsequent interval tick.
    function prepareTimerHandler(handler,repeat) {
        const sink = "WorkerGlobalScope " + (repeat ? "setInterval" : "setTimeout");
        const source = trustedInputs.string(handler,"TrustedScript",sink);
        if (reportPolicy(policyCheck(null,false), false, "", source)) return null;
        const run=__timer_script(source);
        return function () { run(lp[0]); };
    }
    function timerArgument(handler) {
        if (typeof handler === "function" || trustedInputs.data(handler,"TrustedScript") !== undefined) return handler;
        return `${handler}`;
    }
    function timerTimeout(value) {
        var number = Number(value);
        if (!Number.isFinite(number) || number === 0) return 0;
        number = Math.trunc(number);
        number = ((number % 4294967296) + 4294967296) % 4294967296;
        if (number >= 2147483648) number -= 4294967296;
        return Math.max(0, number);
    }
    function timerDelay(timeout, parentNesting) {
        return parentNesting > 5 && timeout < 4 ? 4 : timeout;
    }
    function addTimer(fn, timeout, args, interval, previousId, parentNesting) {
        fn = timerArgument(fn);
        timeout = timerTimeout(timeout);
        if (typeof fn !== "function") {
            fn = prepareTimerHandler(fn,interval);
            if (fn === null) return 0;
        }
        parentNesting = parentNesting === undefined ? WK.activeNesting : parentNesting;
        var id = previousId === undefined ? WK.nextId++ : previousId;
        WK.ids.add(id);
        WK.timers.push({ id: id, at: currentTime() + timerDelay(timeout, parentNesting), timeout: timeout,
                         fn: fn, args: args || [], interval: !!interval, nesting: parentNesting + 1 });
        return id;
    }
    // The worker's current time on the loop's clock.
    function currentTime() {
        return WK.clockAt === null ? WK.nowMs : WK.nowMs + Math.max(0, perfClock() - WK.clockAt);
    }
    function removeTimer(id) {
        id = Number(id) | 0;
        WK.ids.delete(id);
        WK.timers = WK.timers.filter(function (timer) { return timer.id !== id; });
    }

    // DOM #concept-event-dispatch / #concept-event-listener-inner-invoke:
    // worker targets have no parent, but still invoke capture listeners before
    // non-capture listeners, both AT_TARGET, and clean up dispatch state.
    let scopeAbortAPI;
    const ScopeTypeError = TypeError, ListenerMap = Map;
    const LS = new ListenerMap(), targetListeners = new WeakMap();
    const scopeEventSlots = new WeakMap();
    const scopeEventGet = WeakMap.prototype.get.bind(scopeEventSlots);
    const scopeEventSet = WeakMap.prototype.set.bind(scopeEventSlots);
    const scopeDefine = Object.defineProperty;
    const lsGet = Map.prototype.get, lsSet = Map.prototype.set, lsDelete = Map.prototype.delete;
    const lsIndex = Array.prototype.indexOf, lsPush = Array.prototype.push;
    const lsSplice = Array.prototype.splice, lsSlice = Array.prototype.slice;
    // Neither indexed setters nor a species constructor from a modified
    // Array.prototype may observe the listener records.
    const setListPrototype = Object.setPrototypeOf;
    function listenerArray() { return setListPrototype([], null); }
    function scopeEventState(event) {
        const state = scopeEventGet(event);
        if (!state) throw new ScopeTypeError('Illegal Event invocation');
        return state;
    }
    function workerTargetMap(target, create = false) {
        // Web IDL #dfn-create-operation-function: a nullish receiver
        // selects this global. Validate internal slots before conversion.
        if (target == null || target === g) return LS;
        let map = internalsApply(internalsWeakGet, targetListeners, [target]);
        if (map === undefined) throw new ScopeTypeError('Illegal EventTarget invocation');
        if (map === null && create) {
            map = new ListenerMap();
            internalsApply(internalsWeakSet, targetListeners, [target,map]);
        }
        return map;
    }
    // Keep callback lookup on native indexOf even for long listener
    // lists. Do not allocate a bucket for a missing dispatch or removal.
    function lsFind(list, fn, capture) {
        let i = internalsApply(lsIndex, list.fns, [fn]);
        while (i >= 0 && list.caps[i] !== capture)
            i = internalsApply(lsIndex, list.fns, [fn, i+1]);
        return i;
    }
    function removeEntry(map, type, list, index) {
        const entry = list[index];
        entry.removed = true;
        if (entry.signal) scopeAbortAPI.remove(entry.signal, entry.abort);
        internalsApply(lsSplice, list, [index,1]);
        internalsApply(lsSplice, list.fns, [index,1]);
        internalsApply(lsSplice, list.caps, [index,1]);
        if (!list.length) internalsApply(lsDelete, map, [type]);
    }
    // DOM #add-an-event-listener. Read inherited dictionary members
    // first. The signal's abort algorithm removes exactly this listener
    // before abort event dispatch, even with overridden public methods.
    function addListener(type, fn, options) {
        const initial = workerTargetMap(this);
        if (arguments.length < 2) throw new ScopeTypeError('Two arguments required');
        type = `${type}`;
        if (fn != null && typeof fn !== "function" && typeof fn !== "object")
            throw new ScopeTypeError('Expected EventListener');
        let capture = false, once = false, passive = false, signal;
        if (options && (typeof options === "object" || typeof options === "function")) {
            capture = !!options.capture;
            once = !!options.once;
            passive = !!options.passive;
            signal = options.signal;
            if (signal !== undefined && !scopeAbortAPI.isSignal(signal))
                throw new ScopeTypeError('Expected AbortSignal');
        } else capture = !!options;
        if (fn == null || (signal && scopeAbortAPI.aborted(signal))) return;
        // Allocate on first registration. Argument conversion may
        // have already registered a listener on this same target.
        const map = initial || workerTargetMap(this, true);
        let list = internalsApply(lsGet, map, [type]);
        if (!list) {
            list = listenerArray();
            list.fns = listenerArray();
            list.caps = listenerArray();
            internalsApply(lsSet, map, [type,list]);
        } else if (lsFind(list, fn, capture) >= 0) return;
        const entry = {__proto__:null,fn,capture,once,passive,signal,removed:false};
        internalsApply(lsPush,list,[entry]);
        internalsApply(lsPush,list.fns,[fn]);
        internalsApply(lsPush,list.caps,[capture]);
        if (signal) {
            entry.abort = () => {
                if (entry.removed) return;
                const index = internalsApply(lsIndex, list, [entry]);
                if (index >= 0) removeEntry(map, type, list, index);
            };
            scopeAbortAPI.add(signal, entry.abort);
        }
    }
    function removeListener(type, fn, options) {
        const initial = workerTargetMap(this);
        if (arguments.length < 2) throw new ScopeTypeError('Two arguments required');
        type = `${type}`;
        if (fn != null && typeof fn !== "function" && typeof fn !== "object")
            throw new ScopeTypeError('Expected EventListener');
        const capture = options && (typeof options === "object" || typeof options === "function") ? !!options.capture : !!options;
        const map = initial || workerTargetMap(this);
        if (!map) return;
        const list = internalsApply(lsGet, map, [type]);
        if (!list || fn == null) return;
        const index = lsFind(list, fn, capture);
        if (index >= 0) removeEntry(map, type, list, index);
    }
    // DOM #concept-event-dispatch with EventTarget's "get the parent": worker
    // targets have no parent, except that Indexed Database defines request ->
    // transaction -> connection (IndexedDB 3 §2.7.1 and §2.8). Kept internal so
    // author properties cannot rewrite an event path.
    const scopeEventParents = new WeakMap();
    // DOM's legacy listener-exception output, used only by Indexed Database.
    const listenerExceptionEvents = new WeakSet();
    // #concept-event-listener-invoke for one path entry and phase: 0 runs
    // capture listeners, 1 the others (at target both, in that order).
    function invokeScopeListeners(state, ev, current, capture) {
        // Clone separately for each invocation, as DOM requires. A listener
        // added during capture may run during the next phase.
        const map = workerTargetMap(current);
        if (!map) return;
        const list = internalsApply(lsGet, map, [state.type]);
        if (!list) return;
        const snap = list.length === 1 ? [list[0]] : internalsApply(lsSlice, list, []);
        for (var i = 0; i < snap.length; i++) {
            var entry = snap[i];
            if (entry.removed || entry.capture !== capture) continue;
            if (entry.once) removeEntry(map, state.type, list, lsFind(list,entry.fn,entry.capture));
            state.passive = entry.passive;
            try {
                if (typeof entry.fn === "function") internalsApply(entry.fn, current, [ev]);
                else internalsApply(entry.fn.handleEvent, entry.fn, [ev]);
            }
            // DOM #concept-event-listener-inner-invoke reports the exception.
            catch (e) { listenerExceptionEvents.add(ev); reportException(e, state.type + " handler"); }
            finally {
                if (state.databaseDispatch) __indexed_db("listener-returned");
                state.passive = false;
            }
            if (state.immediate) break;
        }
    }
    function dispatchScopeEvent(ev, preserveTrusted, target) {
        if (target == null) target = g;
        workerTargetMap(target);
        var state = scopeEventState(ev);
        if (state.dispatching) throw new g.DOMException('Event is already being dispatched','InvalidStateError');
        if (!preserveTrusted) state.isTrusted = false;
        listenerExceptionEvents.delete(ev);
        var path = [target], parent = scopeEventParents.get(target);
        while (parent) { path.push(parent); parent = scopeEventParents.get(parent); }
        state.dispatching = true; state.target = target; state.path = path;
        try {
            // Capturing: from the root down to the target's parent.
            state.eventPhase = 1;
            for (var c = path.length - 1; c >= 1 && !state.stopped; c--) {
                state.currentTarget = path[c];
                invokeScopeListeners(state, ev, path[c], true);
            }
            // At target: capture listeners, then the others.
            state.eventPhase = 2; state.currentTarget = target;
            for (var phase = 0; phase < 2 && !state.stopped; phase++)
                invokeScopeListeners(state, ev, target, phase === 0);
            // Bubbling: up the path for a bubbling event.
            if (state.bubbles) {
                state.eventPhase = 3;
                for (var b = 1; b < path.length && !state.stopped; b++) {
                    state.currentTarget = path[b];
                    invokeScopeListeners(state, ev, path[b], false);
                }
            }
        } finally {
            state.currentTarget = null; state.eventPhase = 0; state.path = null;
            state.dispatching = false; state.stopped = false; state.immediate = false;
        }
        return !state.defaultPrevented;
    }
    function fireScope(type, ev) {
        dispatchScopeEvent(ev, true);
    }

    // --- Event / MessageEvent / ErrorEvent ---
    function initializeScopeEvent(event, type, init, count) {
        if (!count) throw new TypeError('Missing event type');
        type = `${type}`;
        if (init != null && typeof init !== 'object' && typeof init !== 'function') throw new TypeError('Expected EventInit dictionary');
        init = init || {};
        const bubbles = !!init.bubbles, cancelable = !!init.cancelable, composed = !!init.composed;
        scopeEventSet(event, {__proto__:null,type,bubbles,cancelable,composed,defaultPrevented:false,
            target:null,currentTarget:null,eventPhase:0,isTrusted:false,
            timeStamp:perfFloor(perfClock()*10)/10-perfOrigin,
            dispatching:false,stopped:false,immediate:false,passive:false});
        scopeDefine(event, "isTrusted", {
            configurable: false, enumerable: true,
            get: trustedGetter
        });
    }
    // Web IDL #Unforgeable. Share the getter, never the event state.
    const trustedGetter = {["get isTrusted"]() { return scopeEventState(this).isTrusted; }}["get isTrusted"];
    function Event(type, init) {
        if (!new.target) throw new TypeError('Event requires construction');
        initializeScopeEvent(this,type,init,arguments.length);
    }
    for (const name of ['type','target','currentTarget','eventPhase','bubbles','cancelable','defaultPrevented','composed','timeStamp']) {
        const get = {get() { return scopeEventState(this)[name]; }}.get;
        scopeDefine(get,'name',{value:'get '+name,configurable:true});
        scopeDefine(Event.prototype,name,{get,enumerable:true,configurable:true});
    }
    Object.assign(Event.prototype, {
        preventDefault() { const state=scopeEventState(this); if(state.cancelable && !state.passive)state.defaultPrevented=true; },
        stopPropagation() { scopeEventState(this).stopped=true; },
        stopImmediatePropagation() { const state=scopeEventState(this); state.stopped=true;state.immediate=true; },
        composedPath() { const state=scopeEventState(this); return state.dispatching && state.path ? state.path.slice() : []; },
        initEvent(type, bubbles=false, cancelable=false) {
            const state=scopeEventState(this);
            if(!arguments.length)throw new TypeError('Missing event type');
            type=`${type}`; bubbles=!!bubbles;cancelable=!!cancelable;
            if(state.dispatching)return;
            state.type=type;state.bubbles=bubbles;state.cancelable=cancelable;state.target=null;
            state.stopped=false;state.immediate=false;state.defaultPrevented=false;state.isTrusted=false;
        }
    });
    Object.defineProperties(Event.prototype, {
        srcElement:{get() {return scopeEventState(this).target;},enumerable:true,configurable:true},
        cancelBubble:{get() {return scopeEventState(this).stopped;},set(value) {const state=scopeEventState(this);if(value)state.stopped=true;},enumerable:true,configurable:true},
        returnValue:{get() {return !scopeEventState(this).defaultPrevented;},set(value) {const state=scopeEventState(this);if(!value && state.cancelable && !state.passive)state.defaultPrevented=true;},enumerable:true,configurable:true}
    });
    for (const [name,value] of [['NONE',0],['CAPTURING_PHASE',1],['AT_TARGET',2],['BUBBLING_PHASE',3]]) {
        scopeDefine(Event,name,{value,enumerable:true}); scopeDefine(Event.prototype,name,{value,enumerable:true});
    }
    g.Event = Event;
    // DOM #interface-customevent. Use the original initEvent steps,
    // including the dispatch guard, regardless of prototype overrides.
    const scopeInit = Event.prototype.initEvent;
    function customEventState(event) {
        const state = scopeEventState(event);
        if (!workerSlotOwn(state, "detail")) throw new ScopeTypeError('Expected CustomEvent');
        return state;
    }
    g.CustomEvent = class CustomEvent extends Event {
        constructor(type, init = undefined) {
            if (!arguments.length) throw new ScopeTypeError('Missing event type');
            super(type, init);
            const detail = init == null ? undefined : init.detail;
            scopeEventState(this).detail = detail === undefined ? null : detail;
        }
        get detail() { return customEventState(this).detail; }
        initCustomEvent(type, bubbles = false, cancelable = false, detail = null) {
            const state = customEventState(this);
            if (!arguments.length) throw new ScopeTypeError('Missing event type');
            internalsApply(scopeInit, this, [type,bubbles,cancelable]);
            if (!state.dispatching) state.detail = detail;
        }
    };
    // MessageEvent, ErrorEvent and CloseEvent: the shared HTML_EVENTS block.
    // A worker has no WindowProxy; its MessageEventSource is a MessagePort.
    let messagePortBrand = null;
    g.__html_events_ports = function (brand) { messagePortBrand = brand; };
    g.__html_events_adapter = {
        Event,
        isMessageEventSource(value) { return !!(messagePortBrand && messagePortBrand(value)) || workerSlotOwn(internalsFor(value),"serviceWorker")?.value?.kind === "ServiceWorker"; },
        isMessagePort(value) { return !!(messagePortBrand && messagePortBrand(value)); },
        dispatching(event) { return scopeEventState(event).dispatching; },
    };
    /*__HTML_EVENTS_SHARED__*/
    const htmlEventsAPI = g.__html_events_api;
    delete g.__html_events_api;
    const MessageEvent = htmlEventsAPI.MessageEvent, ErrorEvent = htmlEventsAPI.ErrorEvent;
    const CloseEvent = htmlEventsAPI.CloseEvent;
    /*__HANDLER_NAMES_SHARED__*/
    const policyCheck = g.__trusted_type_policy;
    delete g.__trusted_type_policy;
    const connectPolicy = g.__connect_policy;
    delete g.__connect_policy;
    const ttAdapter = {
        slot: value => internalsApply(internalsWeakGet, internalSlotMap, [value]),
        required: () => policyCheck(null),
        check(name,duplicate,sink,source,sourceFile,lineNumber,columnNumber) {
            return reportPolicy(policyCheck(null,name,duplicate),name, sink, source,sourceFile,lineNumber,columnNumber);
        },
    };
    WK.reportConnection = (policies,url) => reportPolicy(policies,undefined,"",url);
    function connectBlocked(url) {return reportPolicy(connectPolicy(null,url),undefined,"",url);}
    function reportPolicy(encoded,name,sink,source,sourceFile="",lineNumber=0,columnNumber=0) {
            if (!encoded) return false;
            const policies = workerJsonParse(encoded);
            let blocked = false;
            const directive = name === false ? "script-src" : name === undefined ? "connect-src" : name === null ? "require-trusted-types-for" : "trusted-types";
            const excerpt = name === undefined ? "" : name === null ? sink + "|" + source.slice(0,40)
                : name === false ? source.slice(0,40) : name.slice(0,40);
            for (let i=0;i<policies.length;++i) {
                const policy = name === false ? policies[i][0] : policies[i];
                const sample = name === false && !policies[i][1] ? "" : excerpt;
                if (!policy.report_only) blocked = true;
                platformTasks.push(() => dispatchScopeEvent(trustedScopeEvent(htmlEventsAPI.SecurityPolicyViolationEvent,
                    "securitypolicyviolation",{bubbles:true, composed:true, documentURI:cfg.url,
                    blockedURI:name === false ? "eval" : name === undefined ? source.split("#")[0] : name === null ? "trusted-types-sink" : "trusted-types-policy",
                    effectiveDirective:directive, violatedDirective:directive, sample, sourceFile,lineNumber,columnNumber,
                    originalPolicy:policy.text,disposition:policy.report_only ? "report" : "enforce"}),true));
            }
            return blocked;
    }
    /*__TRUSTED_TYPES_SHARED__*/
    WK.codeForEval=trustedInputs.codeForEval;
    WK.checkCompilation=trustedInputs.checkCompilation;

    for (const C of [Event,g.CustomEvent]) {
        scopeDefine(C,'prototype',{writable:false});
        scopeDefine(C,'length',{value:1,configurable:true});
        scopeDefine(C.prototype,'constructor',{value:C,writable:true,configurable:true});
        scopeDefine(C.prototype,Symbol.toStringTag,{value:C.name,configurable:true});
    }

    function trustedScopeEvent(C, type, init) {
        var ev = C === MessageEvent ? htmlEventsAPI.platformMessageEvent(type, init) : new C(type, init);
        scopeEventState(ev).isTrusted = true;
        return ev;
    }

    // Web IDL #interface-prototype-object / #dfn-create-a-platform-object.
    // Only the final interface of a worker is [Global]. WorkerGlobalScope
    // contributes ordinary inherited members, including its mixins. The
    // AudioWorklet bootstrap removes its temporary worker bindings later.
    function WorkerGlobalScope() { throw new ScopeTypeError("Illegal constructor"); }
    const workerBase = cfg.worklet ? g : WorkerGlobalScope.prototype;
    function workerReceiver(value) {
        if (value != null && value !== g) throw new ScopeTypeError("Illegal WorkerGlobalScope invocation");
        return g;
    }
    const commonHandlers = ["error", "languagechange", "offline", "online", "rejectionhandled", "unhandledrejection"];
    // Event-handler IDL attributes participate in the same listener list, at
    // the point where a non-null callback is assigned. This preserves the DOM
    // event listener registration order relative to addEventListener().
    // SharedWorkerGlobalScope has onconnect instead of DedicatedWorkerGlobalScope's
    // onmessage/onmessageerror (HTML #shared-workers-and-the-sharedworkerglobalscope-interface).
    // WorkerGlobalScope adds onerror, onlanguagechange, onoffline, ononline,
    // onrejectionhandled and onunhandledrejection (HTML #the-workerglobalscope-common-interface).
    (cfg.service ? ["install", "activate", "fetch", "message", "messageerror", "cookiechange"] : cfg.shared ? ["connect"] : ["message", "messageerror"]).concat(commonHandlers).forEach(function (type) {
        // HTML #event-handler-attributes: [LegacyTreatNonObjectAsNull]
        // EventHandler; activation appends one listener that keeps its place.
        // The handler's listener is added and removed with the platform's
        // own operations: author code that replaces addEventListener never
        // observes or intercepts an event handler's activation.
        var callback = null, listener = null;
        const name = "on" + type;
        const accessors = {
            get [name]() { workerReceiver(this); return callback; },
            set [name](value) {
                workerReceiver(this);
                callback = (typeof value === "object" && value !== null) || typeof value === "function" ? value : null;
                if (callback === null) {
                    if (listener) internalsApply(removeListener, g, [type,listener]);
                    listener = null;
                } else if (!listener) {
                    listener = function (event) { processEventHandler(callback, event); };
                    internalsApply(addListener, g, [type,listener]);
                }
            }
        };
        scopeDefine(commonHandlers.includes(type) ? workerBase : g, name, workerSlotOwn(accessors, name));
    });
    // HTML #the-event-handler-processing-algorithm: an ErrorEvent "error" at
    // the global calls onerror with (message, source, lineno, colno, error),
    // and true cancels it; any other handler cancels by returning false.
    function processEventHandler(callback, event) {
        if (typeof callback !== "function") return;
        var special = event.type === "error" && htmlEventsAPI.isErrorEvent(event);
        var returnValue = special
            ? internalsApply(callback, g, [event.message, event.filename, event.lineno, event.colno, event.error])
            : internalsApply(callback, g, [event]);
        if (special ? returnValue === true : returnValue === false) event.preventDefault();
    }
    // HTML #report-an-exception for a worker global. An unhandled report of a
    // dedicated worker goes on to the Worker object in its owner (the host
    // forwards the record); a shared worker keeps it (#run-a-worker).
    var errorReportingMode = false;
    function reportException(exception, label) {
        reportErrorInformation(htmlEventsAPI.errorInformation(exception), label, exception);
    }
    // #report-an-exception from its extracted information. A nested worker's
    // unhandled report arrives with omitError set: info.error is null.
    function reportErrorInformation(info, label, exception) {
        var notHandled = true;
        if (!errorReportingMode) {
            errorReportingMode = true;
            try {
                notHandled = dispatchScopeEvent(trustedScopeEvent(ErrorEvent, "error", {cancelable: true,
                    message: info.message, filename: info.filename, lineno: info.lineno, colno: info.colno,
                    error: info.error}), true);
            } finally { errorReportingMode = false; }
        }
        if (!notHandled) return;
        if (cfg.shared) {
            WK.consoleLines.push(label ? errStr(label, exception)
                : info.message + (info.filename ? " at " + info.filename + ":" + info.lineno + ":" + info.colno : ""));
            return;
        }
        // The owner's console also receives this worker's diagnostic line.
        if (label) WK.consoleLines.push(errStr(label, exception));
        WK.errors.push("\u0001error " + JSON.stringify({message: info.message, filename: info.filename,
            lineno: info.lineno, colno: info.colno}));
    }
    WK.reportException = reportException;
    // HTML #dom-reporterror.
    scopeDefine(workerBase, "reportError", {writable: true, enumerable: true, configurable: true,
        value: {reportError(e) {
            workerReceiver(this);
            if (arguments.length < 1) throw new TypeError("reportError requires 1 argument");
            reportException(e);
        }}.reportError});

    // DOMException is the shared Web IDL interface (worker_prelude() runs its block first).

    // HTML #event-handler-idl-attributes on platform objects of this worker
    // (Worker, IndexedDB requests, transactions and connections): an
    // activated handler appends one listener that keeps its place, and a
    // false return value cancels the event (#the-event-handler-processing-algorithm).
    const targetHandlerSlots = new WeakMap();
    function installTargetHandlers(proto, types, check) {
        types.forEach(function (type) {
            var name = "on" + type;
            var accessors = {
                get [name]() {
                    if (!check(this)) throw new TypeError("Illegal invocation");
                    var handlers = targetHandlerSlots.get(this), handler = handlers && handlers.get(type);
                    return handler ? handler.value : null;
                },
                set [name](value) {
                    if (!check(this)) throw new TypeError("Illegal invocation");
                    workerTargetMap(this);
                    var handlers = targetHandlerSlots.get(this);
                    if (!handlers) { handlers = new Map(); targetHandlerSlots.set(this, handlers); }
                    value = (typeof value === "object" && value !== null) || typeof value === "function" ? value : null;
                    var handler = handlers.get(type), target = this;
                    if (value === null) {
                        if (handler) { removeListener.call(target, type, handler.listener); handlers.delete(type); }
                    } else if (handler) handler.value = value;
                    else {
                        handler = { value: value, listener: function (event) {
                            var callback = handler.value;
                            if (typeof callback === "function" && callback.call(target, event) === false) event.preventDefault();
                        } };
                        handlers.set(type, handler);
                        addListener.call(target, type, handler.listener);
                    }
                }
            };
            var descriptor = Object.getOwnPropertyDescriptor(accessors, name);
            Object.defineProperty(proto, name, { get: descriptor.get, set: descriptor.set, enumerable: true, configurable: true });
        });
    }
    g.EventTarget = class EventTarget {
        constructor() { internalsApply(internalsWeakSet, targetListeners,[this,null]); }
        addEventListener(type, callback, options) { internalsApply(addListener, this, arguments); }
        removeEventListener(type, callback, options) { internalsApply(removeListener, this, arguments); }
        dispatchEvent(event) { return dispatchScopeEvent(event, false, this); }
    };
    scopeDefine(g.EventTarget.prototype,Symbol.toStringTag,{value:'EventTarget',configurable:true});
    for (const name of ['addEventListener','removeEventListener','dispatchEvent']) {
        const descriptor=Object.getOwnPropertyDescriptor(g.EventTarget.prototype,name);
        descriptor.enumerable=true;scopeDefine(g.EventTarget.prototype,name,descriptor);
        scopeDefine(descriptor.value,'length',{value:name==='dispatchEvent' ? 1 : 2,configurable:true});
    }
    // Resource Timing fires at the worker's Performance EventTarget. The
    // shared implementation receives only the private flat-target adapter,
    // never a Window or a fabricated Document.
    g.__performance_adapter = {
        config: cfg,
        add(target, type, callback, options) { addListener.call(target,type,callback,options); },
        remove(target, type, callback, options) { removeListener.call(target,type,callback,options); },
        bufferFull(target) {
            dispatchScopeEvent(trustedScopeEvent(Event,'resourcetimingbufferfull',{}),true,target);
        }
    };
    // The shared AbortSignal block's view of this worker's events.
    g.__abort_adapter = {
        EventTarget: g.EventTarget,
        add(target, type, callback) { addListener.call(target, type, callback); },
        remove(target, type, callback) { removeListener.call(target, type, callback); },
        fire(target, type) { dispatchScopeEvent(trustedScopeEvent(Event, type, {}), true, target); },
        report(error) { WK.errors.push(errStr("abort algorithm", error)); },
    };
    // createImageBitmap() sources of a worker: the canvas block below
    // recognizes OffscreenCanvas; there are no element sources.
    let canvasBitmapSource = null;
    g.__bitmap_adapter = {
        queue(fn) { bitmapTasks.push(fn); },
        source(image, snapshot) { return canvasBitmapSource ? canvasBitmapSource(image, snapshot) : undefined; }
    };
    // The shared canvas block's view of this worker: OffscreenCanvas events,
    // its blob serialization tasks and, in a dedicated worker, the
    // AnimationFrameProvider whose rendering updates the Rust loop drives.
    g.__canvas_adapter = {
        EventTarget: g.EventTarget, control: WK, shared: !!cfg.shared || !!cfg.service,
        add(target, type, callback) { addListener.call(target, type, callback); },
        remove(target, type, callback) { removeListener.call(target, type, callback); },
        fire(target, type, cancelable, C, init) {
            const event = trustedScopeEvent(C || Event, type, {...init, cancelable: !!cancelable});
            dispatchScopeEvent(event, true, target);
            return !event.defaultPrevented;
        },
        queue(fn) { bitmapTasks.push(fn); },
        report(error) { reportException(error); },
        origin() { return lp[8] || "null"; },
        now() { return perfFloor(perfClock() * 10) / 10 - perfOrigin; },
        loopTime() { return currentTime(); },
        setBitmapSource(fn) { canvasBitmapSource = fn; }
    };
    g.__port_adapter = {
        slots: new WeakMap(), EventTarget: g.EventTarget,
        eventObject(value) { return scopeEventGet(value) !== undefined ||
            internalsApply(internalsWeakGet, targetListeners, [value]) !== undefined; },
        add(target, type, callback) { addListener.call(target, type, callback); },
        remove(target, type, callback) { removeListener.call(target, type, callback); },
        origin() { return lp[8] || "null"; },
        storageKey: workerStorageKey,
        // #eligible-for-messaging: a WorkerGlobalScope whose closing flag is false.
        eligible() { return !workerClosing; },
        deliver(target, type, init) { dispatchScopeEvent(trustedScopeEvent(MessageEvent, type, init), true, target); }
    };

    // The shared Worker block's view of this worker (HTML: Worker is
    // [Exposed=(Window,DedicatedWorker,SharedWorker)]): nested dedicated
    // workers are owned by this global; their events are tasks of this loop.
    g.__worker_adapter = {
        trustedInputs,
        control: WK, EventTarget: g.EventTarget, Event, MessageEvent, ErrorEvent,
        fire(target, C, type, init) { return dispatchScopeEvent(trustedScopeEvent(C, type, init), true, target); },
        fireWorkerError(target, init) {
            const event = trustedScopeEvent(ErrorEvent, "error", init);
            if (dispatchScopeEvent(event, true, target)) return () => !scopeEventState(event).defaultPrevented;
        },
        handlers(proto, types, check) { installTargetHandlers(proto, types, check); },
        parseURL(url) { var parsed = __url_parse(url, lp[0]); return parsed ? parsed[0] : null; },
        serialize(message, transfer) { return portAPI.serialize(message, transfer); },
        deserialize(packet, shared) { return portAPI.deserialize(packet, false, shared); },
        optionsTransfer(options) { return portAPI.optionsTransfer(options); },
        stringify(packet) { return portAPI.stringify(packet); },
        // #report-an-exception for this global with omitError set.
        reportUnhandled(info) {
            reportErrorInformation({message: info.message, filename: info.filename, lineno: info.lineno,
                colno: info.colno, error: null});
        },
        failed(message) { if (WK.consoleLines.length < 100) WK.consoleLines.push("worker: " + message); },
        console(line) { if (WK.consoleLines.length < 100) WK.consoleLines.push("worker: " + line); },
    };

    // Web IDL #js-attributes and #Replaceable. A replaceable attribute
    // creates an own data property on the receiving global.
    function defineScopeAttribute(name, kind, read, target = workerBase) {
        const accessors = {
            ["get " + name]() { workerReceiver(this); return read(); },
            ["set " + name](value) {
                scopeDefine(workerReceiver(this), name,
                    {__proto__:null, value, writable:true, enumerable:true, configurable:true});
            },
        };
        scopeDefine(target, name, {
            get: accessors["get " + name],
            set: kind === "replaceable" ? accessors["set " + name] : undefined,
            enumerable: true, configurable: true,
        });
    }

    // The shared blocks install their global entries before this final
    // step. Web IDL #Global places members of the inherited interface
    // on its prototype. Keep the original brand-checked getter where
    // the shared implementation supplies one.
    function installSharedWorkerMembers() {
        for (const name of ["navigator","trustedTypes","crypto","caches","indexedDB"]) {
            const descriptor = workerSlotOwn(g,name);
            if (!descriptor) continue;
            delete g[name];
            if (name === "navigator" || name === "trustedTypes")
                scopeDefine(workerBase,name,descriptor);
            else defineScopeAttribute(name,"readonly",() => internalsApply(descriptor.get,g,[]));
        }
        // Web IDL #dfn-create-operation-function rejects the returned
        // Promise on receiver errors. Do not consult a replaced Promise.
        const reject = Promise.reject, promise = Promise;
        for (const name of ["fetch","createImageBitmap"]) {
            const operation = g[name];
            delete g[name];
            workerBase[name] = {[name](input) {
                if (this != null && this !== g)
                    return internalsApply(reject,promise,[new ScopeTypeError("Illegal WorkerGlobalScope invocation")]);
                return internalsApply(operation,g,arguments);
            }}[name];
        }
    }

    // --- self / postMessage / close / on* (DedicatedWorkerGlobalScope) ---
    // HTML #dom-workerglobalscope-self (readonly) and #dom-dedicatedworker-
    // globalscope-name / #dom-sharedworkerglobalscope-name ([Replaceable]).
    defineScopeAttribute("self", "readonly", function () { return g; });
    var workerName = cfg.name || "";
    if (!cfg.service) defineScopeAttribute("name", "replaceable", function () { return workerName; }, g);
    if (!cfg.shared && !cfg.service) g.postMessage = {postMessage(message) {
        workerReceiver(this);
        if (arguments.length === 0) throw new TypeError("postMessage requires a message");
        const packet = portAPI.serialize(message, portAPI.optionsTransfer(arguments[1]));
        __worker_self_post(portAPI.stringify(packet), packet.shared);
    }}.postMessage;
    if (!cfg.service) g.close = {close() { workerReceiver(this); workerClosing = true; __worker_self_close(); }}.close;
    {
        // HTML #the-workerglobalscope-common-interface, #dedicated-workers-and-the-
        // dedicatedworkerglobalscope-interface and #shared-workers-and-the-
        // sharedworkerglobalscope-interface: a worker's global is a
        // DedicatedWorkerGlobalScope or a SharedWorkerGlobalScope, both
        // inheriting WorkerGlobalScope. Scripts (and testharness.js) use these
        // interfaces to tell the worker kinds apart.
        const illegal = function () { throw new ScopeTypeError("Illegal constructor"); };
        const kind = cfg.service ? "ServiceWorkerGlobalScope" : cfg.shared ? "SharedWorkerGlobalScope" : "DedicatedWorkerGlobalScope";
        const KindGlobalScope = { [kind]: function () { illegal(); } }[kind];
        Object.setPrototypeOf(WorkerGlobalScope, g.EventTarget);
        Object.setPrototypeOf(WorkerGlobalScope.prototype, g.EventTarget.prototype);
        Object.setPrototypeOf(KindGlobalScope, WorkerGlobalScope);
        Object.setPrototypeOf(KindGlobalScope.prototype, WorkerGlobalScope.prototype);
        for (const [C, tag] of [[WorkerGlobalScope, "WorkerGlobalScope"], [KindGlobalScope, kind]]) {
            Object.defineProperty(C, "prototype", {writable: false});
            Object.defineProperty(C.prototype, Symbol.toStringTag, {value: tag, configurable: true});
            Object.defineProperty(g, tag, {value: C, writable: true, configurable: true});
        }
        Object.setPrototypeOf(g, KindGlobalScope.prototype);
    }

    // --- timers / microtasks / performance ---
    // HTML #timers and #microtask-queuing: distinct non-constructor operations
    // with Web IDL lengths (the shortest overload's required arguments).
    function scheduleWorkerTimer(receiver,args,repeat) {
        workerReceiver(receiver);
        if (!args.length) throw new TypeError("Missing timer handler");
        return addTimer(args[0],args[1],Array.prototype.slice.call(args,2),repeat);
    }
    workerBase.setTimeout = __callback_api((_,self,args)=>scheduleWorkerTimer(self,args,false),"setTimeout",1,false,true);
    workerBase.setInterval = __callback_api((_,self,args)=>scheduleWorkerTimer(self,args,true),"setInterval",1,false,true);
    workerBase.clearTimeout = {clearTimeout(id=0){workerReceiver(this);removeTimer(id);}}.clearTimeout;
    workerBase.clearInterval = {clearInterval(id=0){workerReceiver(this);removeTimer(id);}}.clearInterval;
    // Captured intrinsics keep the microtask queue independent of later
    // writes to globalThis.Promise, as in a Window.
    const microtaskPromise = Promise.resolve(), microtaskThen = Promise.prototype.then;
    workerBase.queueMicrotask = {queueMicrotask(fn) {
        workerReceiver(this);
        if (typeof fn !== "function") throw new ScopeTypeError("Expected a microtask callback");
        internalsApply(microtaskThen, microtaskPromise, [function () {
            try { fn(); } catch (e) { reportException(e); }
        }]);
    }}.queueMicrotask;
    // HR-Time #now-method / #dfn-coarsen-time: use the shared native monotonic
    // clock, independently of Date's integral milliseconds or author overrides.
    // HTML #run-a-worker records the origin before the worker prelude runs.
    var perfClock = g.__clock_now, perfFloor = Math.floor;
    delete g.__clock_now;
    var perfOrigin = perfFloor((cfg.timeOrigin === undefined ? perfClock() : cfg.timeOrigin) * 10) / 10;
    var workerPerformance = Object.assign(new g.EventTarget(), {
        now: function () { return perfFloor(perfClock() * 10) / 10 - perfOrigin; },
        timeOrigin: perfOrigin
    });
    // HR Time #the-performance-attribute: [Replaceable].
    defineScopeAttribute("performance", "replaceable", function () { return workerPerformance; });

    /*__CONSOLE_SHARED__*/
    // Console lines reach the owner's developer console after each task.
    g.console = createConsole(line => {
        if (WK.consoleLines.length < 100) consoleAppend(WK.consoleLines, line);
    }, workerPerformance.now).namespace;
    Object.defineProperty(g, "console", { value: g.console, writable: true, enumerable: false, configurable: true });
    Object.defineProperty(g.console, Symbol.toStringTag, { value: "console", configurable: true });

    // --- location (WorkerLocation) ---
    var lp = __url_parse(cfg.url, null) || [cfg.url, "", "", "", "", "/", "", "", "", "", ""];
    // HTML #run-a-worker uses the fetched script's response URL as its API
    // base URL. This includes a response forwarded by a service worker.
    WK.scriptURL=function(url){cfg.url=url;lp=__url_parse(url,null)||lp;};
    // The worker's storage key: its origin, partitioned by the top-level site
    // when its owner had a cross-site ancestor (the Window prelude's
    // `storageKeyFor`; Client-Side Storage Partitioning). "null" has none.
    var storagePartition = typeof cfg.storagePartition === "string" ? cfg.storagePartition : "";
    function workerStorageKey() {
        var origin = lp[8] || "null";
        if (origin === "null" || storagePartition === "null") return "null";
        return storagePartition === "" ? origin : origin + "^" + storagePartition;
    }
    // HTML #worker-locations: WorkerGlobalScope's [SameObject] location is a
    // WorkerLocation whose members reflect the worker's URL; none is writable.
    class WorkerLocation {
        constructor() { throw new ScopeTypeError("Illegal constructor"); }
    }
    const workerLocation = internalsCreate(WorkerLocation.prototype);
    const workerLocationFields = [["href", 0], ["origin", 8], ["protocol", 1], ["host", 2], ["hostname", 3],
        ["port", 4], ["pathname", 5], ["search", 6], ["hash", 7]];
    workerLocationFields.forEach(function (field) {
        var get = {[field[0]]() {
            if (this !== workerLocation) throw new TypeError("Illegal WorkerLocation invocation");
            return lp[field[1]];
        }}[field[0]];
        Object.defineProperty(get, "name", {value: "get " + field[0], configurable: true});
        Object.defineProperty(WorkerLocation.prototype, field[0], {get: get, enumerable: true, configurable: true});
    });
    // The href stringifier.
    Object.defineProperty(WorkerLocation.prototype, "toString", {writable: true, enumerable: true, configurable: true,
        value: {toString() {
            if (this !== workerLocation) throw new TypeError("Illegal WorkerLocation invocation");
            return lp[0];
        }}.toString});
    Object.defineProperty(WorkerLocation.prototype, Symbol.toStringTag, {value: "WorkerLocation", configurable: true});
    Object.defineProperty(g, "WorkerLocation", {value: WorkerLocation, writable: true, configurable: true});
    defineScopeAttribute("location", "readonly", () => workerLocation);
    // The shared Indexed Database and Cache Storage blocks' view of this
    // worker: its storage key (the origin, opaque for a data: URL), its events
    // with IndexedDB's event parents and its storage codec; its database
    // tasks alternate with the platform task queue. The databases and caches are the storage key's, shared with Windows.
    g.__indexeddb_adapter = {
        origin: workerStorageKey(), EventTarget: g.EventTarget, Event,
        setParent(target, parent) { scopeEventParents.set(target, parent); },
        fire(target, C, type, init) {
            const event = trustedScopeEvent(C, type, init);
            const state = scopeEventState(event);
            state.databaseDispatch = true;
            try { dispatchScopeEvent(event, true, target); }
            finally { state.databaseDispatch = false; }
            return event;
        },
        listenerThrew(event) { return listenerExceptionEvents.has(event); },
        handlers(proto, types, check) { installTargetHandlers(proto, types, check); },
        frame() { return null; },
        runIn(frame, fn) { fn(); },
        serialize(value) { return WK.messageCodec.serialize(value, true); },
        deserialize(wire) { return WK.messageCodec.deserialize(wire); },
        register(api) { indexedDBTasks = api; },
    };
    g.__cache_storage_adapter = { origin: workerStorageKey(), secure: !!cfg.secureContext };
    // Secure Contexts §1.3: a dedicated worker inherits the owner's secure
    // context when its script URL is potentially trustworthy. Rust computes
    // that relationship, including Blob URL inheritance, at construction.
    defineScopeAttribute("isSecureContext", "readonly", function () { return !!cfg.secureContext; });
    // HTML #dom-origin and Web IDL #Replaceable. A worker's origin is opaque
    // for a data: URL and otherwise its owner's (HTML #run-a-worker), which a
    // same-origin or blob: script URL carries.
    const workerOrigin = lp[8] || "null";
    defineScopeAttribute("origin", "replaceable", () => workerOrigin);
    // HTML #dom-crossoriginisolated: the settings object's cross-origin
    // isolated capability. TRust does not yet isolate agent clusters with
    // COOP/COEP, so the host never sets cfg.crossOriginIsolated outside
    // tests. HTML's realm creation steps delete SharedArrayBuffer from the
    // globals of an agent cluster that is not cross-origin isolated.
    const crossOriginIsolatedCapability = cfg.crossOriginIsolated === true;
    defineScopeAttribute("crossOriginIsolated", "readonly", () => crossOriginIsolatedCapability);
    if (!crossOriginIsolatedCapability) delete g.SharedArrayBuffer;

    // --- navigator (WorkerNavigator), the same honest values as the page ---
    // WHATWG HTML §NavigatorLanguage: languages is a stable FrozenArray and
    // language is its first (most-preferred) entry.
    var navigatorLanguages = Object.freeze((cfg.languages || ["en-US", "en"]).slice());
    // GPC §3.2–§3.4: WorkerNavigator exposes the same top-level preference.
    var navigatorGpc = cfg.globalPrivacyControl !== false;
    g.navigator = {
        userAgent: cfg.ua || "TRust/0.1", appName: "Netscape", appCodeName: "Mozilla", product: "Gecko", productSub: "20100101",
        platform: "Linux", vendor: "", vendorSub: "", language: cfg.language || navigatorLanguages[0], languages: navigatorLanguages, onLine: true,
        hardwareConcurrency: cfg.hwc || 8, maxTouchPoints: 0
    };
    Object.defineProperty(g.navigator, "globalPrivacyControl", {
        configurable: true, enumerable: true,
        get: function () { return navigatorGpc; }
    });
    // The shared Permissions block and the features built on it run in this
    // WorkerGlobalScope through this bootstrap-only adapter (see the Window's).
    g.__feature_adapter = {
        EventTarget: g.EventTarget, window: false, service: !!cfg.service,
        kind: cfg.shared ? "sharedworker" : "worker",
        creationURL: cfg.url,
        native(op, input) { return __service_worker(op, 0, input); },
        bind(control) { WK.serviceResult = control.result; WK.serviceNotice = control.notice; WK.serviceSource = control.source; },
        add(target, type, fn) { addListener.call(target, type, fn); },
        remove(target, type, fn) { removeListener.call(target, type, fn); },
        fire(target, type) { dispatchScopeEvent(trustedScopeEvent(Event, type, {}), true, target); },
        serializeMessage(message, options) { return portAPI.stringify(portAPI.serialize(message, portAPI.optionsTransfer(options))); },
        deserializeMessage(packet) { return portAPI.deserialize(workerJsonParse(packet)); },
        fireMessage(target, type, init) { dispatchScopeEvent(trustedScopeEvent(MessageEvent, type, init), true, target); },
        queue(fn) { platformTasks.push(fn); },
        report(error) { reportException(error); },
        origin() { return lp[8] || "null"; },
        storageKey: workerStorageKey,
        baseURL() { return lp[0]; },
        secure: !!cfg.secureContext,
        context: 0,
    };

    if (cfg.service) {
        const encode = JSON.stringify, parse = workerJsonParse, create = Object.create, each = Map.prototype.forEach, setPrototype=Object.setPrototypeOf;
        const apply = Reflect.apply, fetchKeys=Object.keys;
        const fetchEvents=create(null), fetchBodies=create(null);
        let eventControl, serviceFetch;
        const nativeFetch=(op,id,fields)=>{
            const input=create(null);input.id=id;
            if(fields)for(const key of fetchKeys(fields))input[key]=fields[key];
            return parse(__service_worker(op,0,portAPI.stringify(input)));
        };
        WK.serviceTypes = () => {
            const types=[]; setPrototype(types,null);
            apply(each,LS,[(listeners,type)=>{if(listeners.length)types[types.length]=type;}]);
            return encode(types);
        };
        g.__service_event_adapter = {
            Event, get fetch() { return g.__fetch_api; },
            isMessagePort(value) { return !!portAPI.state(value); },
            isMessageSource(value) {
                const kind=workerSlotOwn(internalsFor(value),"serviceWorker")?.value?.kind;
                return kind==="Client"||kind==="WindowClient"||kind==="ServiceWorker"||!!portAPI.state(value);
            },
            trusted(event) { return scopeEventState(event).isTrusted; },
            dispatching(event) { return scopeEventState(event).dispatching; },
            createTrusted(C, type, init) { return trustedScopeEvent(C, type, init); },
            dispatch(event) { dispatchScopeEvent(event, true, g); },
            complete(id, ok) { const input=create(null);input.id=id;input.ok=ok;__service_worker("complete", 0, encode(input)); },
            response(id, response) {
                let body;
                try {
                    if(response===null)throw null;
                    body=serviceFetch.openServiceResponse(response);
                    if(fetchEvents[id])fetchEvents[id].opaque=body.head.type==="opaque"||body.head.type==="opaqueredirect";
                    fetchBodies[id]=body;
                    const result=nativeFetch("fetchResponse",id,{head:body.head});
                    if(!result.value){body.cancel();delete fetchBodies[id];}
                    else if(!body.head.hasBody)delete fetchBodies[id];
                } catch (_) {
                    if(body)body.cancel();delete fetchBodies[id];
                    nativeFetch("fetchResponse",id,{head:null});
                }
            },
            fallback(id,canceled){nativeFetch("fetchFallback",id,{canceled});},
            bind(control) {
                eventControl=control;serviceFetch=g.__fetch_api;
                WK.serviceEvent = (id, type, init) => {
                const data = parse(init) || {};
                if(type==="fetch"){
                    const request=serviceFetch.createServiceRequest(data);
                    fetchEvents[id]=request;
                    control.dispatch(id,type,{cancelable:true,request:request.request,
                        preloadResponse:data.preload?serviceFetch.servicePreload(request.request,__service_worker("fetchPreload",id)):undefined,
                        clientId:data.clientId,resultingClientId:data.resultingClientId,replacesClientId:data.replacesClientId});
                    return;
                }
                if (type === "message" && typeof data.packet === "string") {
                    // ServiceWorker/postMessage: deserialize in this Realm;
                    // failure dispatches ExtendableMessageEvent messageerror.
                    const source = WK.serviceSource ? WK.serviceSource(data.source) : null;
                    try {
                        const packet = portAPI.deserialize(parse(data.packet));
                        control.dispatch(id, "message", {data: packet.data, origin: data.origin || "", ports: packet.ports, source});
                    } catch (_) {
                        control.dispatch(id, "messageerror", {origin: data.origin || "", source});
                    }
                    return;
                }
                control.dispatch(id, type, data);
            }; },
        };
        WK.serviceControl=(id,op)=>{
            if(op==="pull"){
                const body=fetchBodies[id];
                if(!body){__service_worker("fetchChunk",id,false);return;}
                body.pull(chunk=>{__service_worker("fetchChunk",id,chunk);if(chunk===null||chunk===false){delete fetchBodies[id];delete fetchEvents[id];}});
            } else if(op==="ended"){
                delete fetchEvents[id];delete fetchBodies[id];
            } else if(op==="discard"){
                const body=fetchBodies[id];if(body)body.cancel();delete fetchBodies[id];delete fetchEvents[id];
            } else if(op==="cancel"){
                const request=fetchEvents[id];if(request)request.abort();delete fetchEvents[id];
                const body=fetchBodies[id];if(body)body.cancel();delete fetchBodies[id];
                if(eventControl)eventControl.handled(id,false);
            } else {
                if(eventControl)eventControl.handled(id,op==="handled");
                // An opaque body's native cursor still owns the fetch, even
                // though its bytes never enter this Realm.
                if(!fetchBodies[id]&&!fetchEvents[id]?.opaque)delete fetchEvents[id];
            }
        };
    }

    const cookieScopeTypeError=TypeError;
    g.__cookie_store_adapter = {
        EventTarget: g.EventTarget, Event, window: false, service: !!cfg.service,
        secure: !!cfg.secureContext, creationURL: cfg.url, origin: lp[8] || "null",
        baseURL() { return lp[0]; },
        native(op, input) { return __cookie_store(op, 0, 0, cfg.url, input); },
        queue(fn) { platformTasks.push(fn); },
        fire(target, C, type, init) { dispatchScopeEvent(trustedScopeEvent(C, type, init), true, target); },
        add(target, type, fn) { addListener.call(target, type, fn); },
        remove(target, type, fn) { removeListener.call(target, type, fn); },
        expose(read) {
            const descriptor={get cookieStore(){
                if(this!=null&&this!==g)throw new cookieScopeTypeError("Illegal WorkerGlobalScope invocation");
                return read();
            }};
            scopeDefine(g,"cookieStore",{
                configurable:true,enumerable:true,get:workerSlotOwn(descriptor,"cookieStore").get
            });
        },
        bind(deliver) { WK.cookieStoreChange = deliver; },
    };

    // CSS Font Loading's shared implementation uses this worker's slots,
    // task queue and URL; its font source begins empty, independently of its
    // creator Document (CSS Font Loading 3 #fontfacesource-workers).
    g.__font_adapter = {
        control: WK, slots: internalsFor,
        queue(fn) { platformTasks.push(fn); },
        baseURL() { return lp[0]; },
        fire(target, Interface, type, init) {
            dispatchScopeEvent(trustedScopeEvent(Interface, type, init), true, target);
        },
    };

    // --- atob / btoa ---
    var B64 = "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    workerBase.btoa = {btoa(s) {
        workerReceiver(this);
        if (!arguments.length) throw new ScopeTypeError("One argument required");
        s = String(s); var out = "", i = 0;
        while (i < s.length) {
            var c1 = s.charCodeAt(i++), c2 = s.charCodeAt(i++), c3 = s.charCodeAt(i++);
            var e1 = c1 >> 2, e2 = ((c1 & 3) << 4) | (c2 >> 4), e3 = ((c2 & 15) << 2) | (c3 >> 6), e4 = c3 & 63;
            if (isNaN(c2)) { e3 = 64; e4 = 64; } else if (isNaN(c3)) { e4 = 64; }
            out += B64.charAt(e1) + B64.charAt(e2) + (e3 === 64 ? "=" : B64.charAt(e3)) + (e4 === 64 ? "=" : B64.charAt(e4));
        }
        return out;
    }}.btoa;
    workerBase.atob = {atob(s) {
        workerReceiver(this);
        if (!arguments.length) throw new ScopeTypeError("One argument required");
        // Strict forgiving-base64 (Infra §4.5), matching the page realm.
        s = String(s).replace(/[\t\n\f\r ]+/g, "");
        if (s.length % 4 === 0) s = s.replace(/={1,2}$/, "");
        if (s.length % 4 === 1) throw new g.DOMException("Failed to execute 'atob': The string to be decoded is not correctly encoded.", "InvalidCharacterError");
        var out = "", i = 0, bits = 0, acc = 0;
        while (i < s.length) {
            var idx = B64.indexOf(s.charAt(i++));
            if (idx < 0) throw new g.DOMException("Failed to execute 'atob': The string to be decoded is not correctly encoded.", "InvalidCharacterError");
            acc = (acc << 6) | idx; bits += 6;
            if (bits >= 8) { bits -= 8; out += String.fromCharCode((acc >> bits) & 0xFF); }
        }
        return out;
    }}.atob;

    // --- TextEncoder / TextDecoder ---
    // worker_prelude() replaces the marker below with the Window prelude's
    // shared text codec block (js_platform.js, __TEXT_CODEC_BEGIN__).
    /*__TEXT_CODEC_SHARED__*/

    // Crypto, Blob, File, FileReader, FileReaderSync, FormData and the Fetch
    // interfaces come from the shared platform blocks worker_prelude() appends.

    // --- structuredClone (in-realm, via the shared codec) ---
    workerBase.structuredClone = {structuredClone(value, options = undefined) {
        workerReceiver(this);
        if (!arguments.length) throw new ScopeTypeError("One argument required");
        if (options != null && typeof options !== "object" && typeof options !== "function")
            throw new ScopeTypeError("Expected StructuredSerializeOptions");
        return portAPI.clone(value, options?.transfer);
    }}.structuredClone;

    // --- URLSearchParams / URL ---
    // worker_prelude() replaces the marker below with the Window prelude's
    // shared URL block (js_platform.js, __URL_BEGIN__), which installs both
    // interfaces on this global.
    /*__URL_SHARED__*/
    const URLSearchParams = g.URLSearchParams, URL = g.URL;

    // --- Blob URL store: the page's, in the host (File API #url-model) ---
    // URL.createObjectURL and URL.revokeObjectURL are the shared BLOB_URL
    // block's; this worker's adapter supplies the origin a minted URL
    // serializes and receives the block's resolver.
    let blobURLAPI = null;
    g.__blob_url_adapter = {
        origin() { return lp[8] || "null"; },
        register(api) { blobURLAPI = api; },
    };

    // --- importScripts (HTML #import-scripts-into-worker-global-scope) ---
    // Parse every URL first, then fetch each classic worker-imported script
    // synchronously and run it as a classic script with rethrow errors set:
    // its declarations join the global scope and an exception propagates.
    const importException = g.DOMException, importParse = JSON.parse, importEncode = JSON.stringify;
    const importCreate = Object.create;
    workerBase.importScripts = {importScripts() {
        workerReceiver(this);
        const urls = importCreate(null), records = importCreate(null), count = arguments.length;
        let i;
        for (i = 0; i < count; i++) urls[i] = trustedInputs.urlValue(arguments[i]);
        for (i = 0; i < count; i++) urls[i] = trustedInputs.string(urls[i],"TrustedScriptURL","WorkerGlobalScope importScripts");
        if (cfg.type === "module") throw new TypeError("importScripts() is unavailable in a module worker");
        for (i = 0; i < count; i++) {
            const parsed = __url_parse(urls[i], lp[0]);
            if (!parsed) throw new importException("importScripts: invalid URL " + urls[i], "SyntaxError");
            urls[i] = parsed[0];
            if (!cfg.service) records[i] = __worker_import_script(parsed[0]);
        }
        for (i = 0; i < count; i++) {
            let url = urls[i], source, muted = false;
            if (cfg.service) {
                const input=importCreate(null);input.url=url;
                const imported = importParse(__service_worker("import", 0, importEncode(input)));
                if (imported.error) throw new importException(imported.error.message, imported.error.name);
                source = imported.value.source;
                muted = imported.value.muted;
                // HTML classic worker-imported scripts use the final
                // response URL as their script base/source origin.
                url = imported.value.url;
            } else {
                const imported = records[i] && records[i]();
                if (!imported) throw new importException("importScripts failed to load " + url, "NetworkError");
                source = imported[0];
                url = imported[1];
                muted = imported[2];
            }
            try { __classic_script_run(source, muted ? "about:blank" : url); }
            catch(error) {
                // HTML #run-a-classic-script, rethrow-errors + muted-errors:
                // opaque imported scripts replace abrupt completion with a
                // NetworkError, including a parse error.
                if(muted)throw new importException("Imported script failed", "NetworkError");
                throw error;
            }
        }
    }}.importScripts;

    // The shared rejection block's view of this worker: its events, its
    // platform task queue and its developer console.
    g.__rejection_adapter = {
        Event,
        fire(target, C, type, init) { return dispatchScopeEvent(trustedScopeEvent(C, type, init), true, target); },
        queue(fn) { platformTasks.push(fn); },
        report(reason) {
            var text;
            try { text = reason instanceof Error ? reason.name + ": " + reason.message : String(reason); }
            catch (_) { text = "?"; }
            if (WK.consoleLines.length < 100) WK.consoleLines.push("unhandled rejection: " + text);
        },
    };
    g.__rejection_bind = function (api) { rejectionAPI = api; };
    // The shared File API and Fetch blocks' view of this worker: its events
    // and task queue, its API base URL and origin, and its blob URL store. A
    // worker has no forms, so FormData(form) never matches HTMLFormElement.
    g.__file_adapter = {
        Event, EventTarget: g.EventTarget, worker: true,
        add(target, type, callback) { addListener.call(target, type, callback); },
        remove(target, type, callback) { removeListener.call(target, type, callback); },
        fire(target, C, type, init) { dispatchScopeEvent(trustedScopeEvent(C, type, init), true, target); },
        queue(fn) { platformTasks.push(fn); },
        now: Date.now,
        // A selected file's range reaches a worker through the page's blob
        // URL store: the host registered the file for this agent, which reads
        // it lazily, like a Window, failing once its snapshot state changed.
        readHostFile(range) {
            if (range.end <= range.start) return "";
            var bytes = __file_read(range.id, range.start, range.end);
            if (typeof bytes === "string") return bytes;
            throw new g.DOMException(String(bytes[1]), String(bytes[0]));
        },
    };
    g.__fetch_adapter = {
        connectBlocked,
        baseURL() { return lp[0]; },
        origin() { return lp[8] || "null"; },
        resolveBlobURL(url) {
            var entry = blobURLAPI.resolve(url);
            return entry ? entry.object : null;
        },
        queue(fn) { platformTasks.push(fn); },
        formEntries() { throw new TypeError("FormData constructor: argument 1 is not an HTMLFormElement"); },
    };
    // The shared CRYPTO block settles SubtleCrypto promises in tasks on the
    // crypto task source, which this worker's event loop runs.
    g.__crypto_adapter = { queue(fn) { platformTasks.push(fn); } };
    // The shared XHR block's view of this worker: its events, its platform
    // task queue and its timer list. A worker has no Document request bodies
    // and its responseType never becomes "document".
    // The shared WEBSOCKET block's view of this worker: connection events
    // arrive as host tasks through the control object's `wsEvent`.
    g.__websocket_adapter = {
        EventTarget: g.EventTarget, MessageEvent, CloseEvent,
        add(target, type, callback) { addListener.call(target, type, callback); },
        remove(target, type, callback) { removeListener.call(target, type, callback); },
        fire(target, C, type, init) { dispatchScopeEvent(trustedScopeEvent(C || Event, type, init), true, target); },
        baseURL() { return lp[0]; },
        open(url, protocols) { return connectBlocked(url) ? -1 : __ws_open(url, protocols); },
        send(id, data, binary) { return __ws_send(id, data, binary); },
        close(id, code, reason) { __ws_close(id, code, reason); },
        taskQueue() { return function (fn) { platformTasks.push(fn); }; },
        bind(event) { WK.wsEvent = event; },
    };
    const xhrTimerId = {}, XHRURL = g.URL;
    g.__xhr_adapter = {
        EventTarget: g.EventTarget, isWindow: false,
        add(target, type, callback) { addListener.call(target, type, callback); },
        remove(target, type, callback) { removeListener.call(target, type, callback); },
        fire(target, C, type, init) { dispatchScopeEvent(trustedScopeEvent(C || Event, type, init), true, target); },
        hasListeners(target) {
            const listeners = internalsApply(internalsWeakGet, targetListeners, [target]);
            if (!listeners) return false;
            let found = false;
            listeners.forEach(function (list) { if (list.length) found = true; });
            return found;
        },
        taskQueue() { return function (fn) { platformTasks.push(fn); }; },
        // A worker's query encoding is UTF-8; the href, or null.
        parseURL(url) {
            try { return new XHRURL(url, lp[0]).href; } catch (_) { return null; }
        },
        fullyActive() { return true; },
        now() { return currentTime(); },
        wallClock() { return perfClock(); },
        // send()'s timeout wait, on the timer list but outside the
        // setTimeout() identifier space.
        delay(ms, fn) {
            const entry = { id: xhrTimerId, at: currentTime() + ms, timeout: ms, fn: fn, args: [], interval: false, nesting: 0 };
            WK.timers.push(entry);
            return entry;
        },
        cancelDelay(entry) {
            const index = WK.timers.indexOf(entry);
            if (index >= 0) WK.timers.splice(index, 1);
        },
        documentBody() { return null; },
        documentResponse() { return null; },
    };
    // The shared EVENTSOURCE block's view of this worker: its events, its
    // platform task queue (remote event and networking tasks) and its timer
    // list for the reconnection delay.
    g.__eventsource_adapter = {
        EventTarget: g.EventTarget, MessageEvent,
        add(target, type, callback) { addListener.call(target, type, callback); },
        remove(target, type, callback) { removeListener.call(target, type, callback); },
        create(C, type, init) { return trustedScopeEvent(C || Event, type, init); },
        dispatch(target, event) { dispatchScopeEvent(event, true, target); },
        // A worker's query encoding is UTF-8; the href, or null.
        parseURL(url) {
            try { return new XHRURL(url, lp[0]).href; } catch (_) { return null; }
        },
        remoteEventQueue() { return function (fn) { platformTasks.push(fn); }; },
        networkQueue() { return function (fn) { platformTasks.push(fn); }; },
        delay(ms, fn) {
            const entry = { id: xhrTimerId, at: currentTime() + ms, timeout: ms, fn: fn, args: [], interval: false, nesting: 0 };
            WK.timers.push(entry);
            return entry;
        },
        cancelDelay(entry) {
            const index = WK.timers.indexOf(entry);
            if (index >= 0) WK.timers.splice(index, 1);
        },
    };
})();
