// Web Animations Level 1 (CSSWG 5e83e63e). Called inside the Window
// bootstrap. Keep the timing model in the target Realm and use the DOM
// cascade's parsers and typed interpolation for the actual style values.
function installWebAnimations(g, api) {
    "use strict";
    const {trust, internalsFor, internalsOf, nodeIds, nodeDocumentForRegistry,
        documentFullyActive, domString, trustOf, createTrustedEvent, dispatch,
        setEventHandlerAttribute, getEventHandlerAttribute, promiseJob} = api;
    const lower = String.prototype.toLowerCase;
    const host = __web_animation, apply = Reflect.apply, define = Object.defineProperty;
    const {Event, EventTarget, Element, Document, ShadowRoot, DOMException,
        Promise, TypeError, WeakRef, Symbol, Map, Set} = g;
    const keys = Object.keys, create = Object.create, descriptor = Object.getOwnPropertyDescriptor;
    const serial = JSON.stringify, parse = JSON.parse;
    const finite = Number.isFinite, floor = Math.floor, min = Math.min, max = Math.max;
    const push = Array.prototype.push, sort = Array.prototype.sort, includes = Array.prototype.includes;
    const get = Map.prototype.get, set = Map.prototype.set, mapEach = Map.prototype.forEach;
    const add = Set.prototype.add, remove = Set.prototype.delete, each = Set.prototype.forEach;
    const iterator = Symbol.iterator, pointAt = String.prototype.codePointAt;
    const isObject = value => value !== null && (typeof value === "object" || typeof value === "function");
    function invalid() { throw new TypeError("Invalid Web Animations argument"); }
    function dict(value) {
        if (value == null) return {__proto__:null};
        if (!isObject(value)) invalid();
        return value;
    }
    function number(value) {
        const result = +value;
        if (!finite(result)) invalid();
        return result;
    }
    function optionalTime(value) { return value == null ? null : number(value); }
    function choice(value, choices) {
        const text = domString(value);
        if (!apply(includes, choices, [text])) invalid();
        return text;
    }
    function element(value) {
        if (value == null) return null;
        const id = nodeIds.get(value);
        if (id === undefined || __dom_node_type(id) !== 1) invalid();
        return value;
    }
    function brand(object, key) {
        const record = internalsOf(object)[key];
        if (!record) throw new TypeError("Illegal invocation");
        return record;
    }
    function effectOf(object) {
        const e=brand(object,"animationEffect");
        if (e.animation && e.animation.css) e.animation.css.refresh();
        return e;
    }
    function animationOf(object) {
        const a=brand(object,"animationState");
        if (a.css) a.css.refresh();
        return a;
    }
    const timelineOf = object => brand(object, "animationTimeline");
    function expose(C) {
        const proto = C.prototype;
        define(proto, Symbol.toStringTag, {value:C.name, configurable:true});
        // Web IDL #es-attributes and #es-operations.
        for (const key of Object.getOwnPropertyNames(proto))
            if (key !== "constructor") define(proto, key, {enumerable:true});
        define(g, C.name, {value:C, configurable:true, writable:true});
    }
    const defaultTiming = {
        __proto__: null, delay:0, direction:"normal", duration:"auto", easing:"linear",
        endDelay:0, fill:"auto", iterationStart:0, iterations:1
    };
    const directions = ["normal","reverse","alternate","alternate-reverse"];
    const fills = ["none","forwards","backwards","both","auto"];
    const composites = ["replace","add","accumulate"];
    const keyComposites = ["replace","add","accumulate","auto"];
    const iterations = ["replace","accumulate"];
    const readComposite = value => choice(value,keyComposites);
    function parseEase(text) {
        if (text === "linear") return text;
        const result = host("easing", null, text);
        if (result === null) invalid();
        return result;
    }
    function ease(text, x, before) {
        return text === "linear" ? x : host("sample",null,text,x,before);
    }
    // Web IDL #js-to-dictionary and #js-to-union. Observe each getter
    // once, in lexical order within each dictionary, before validation.
    function readTiming(input) {
        const result = {__proto__:null};
        let v;
        if ((v = input.delay) !== undefined) result.delay = number(v);
        if ((v = input.direction) !== undefined) result.direction = choice(v,directions);
        if ((v = input.duration) !== undefined)
            result.duration = typeof v === "number" ? v : domString(v);
        if ((v = input.easing) !== undefined) result.easing = domString(v);
        if ((v = input.endDelay) !== undefined) result.endDelay = number(v);
        if ((v = input.fill) !== undefined) result.fill = choice(v,fills);
        if ((v = input.iterationStart) !== undefined) result.iterationStart = number(v);
        if ((v = input.iterations) !== undefined) result.iterations = +v;
        return result;
    }
    function validateTiming(input) {
        if (input.iterationStart < 0 ||
            (input.iterations !== undefined && !(input.iterations >= 0)) ||
            (input.duration !== undefined && input.duration !== "auto" &&
             (typeof input.duration !== "number" || !(input.duration >= 0)))) invalid();
        if (input.easing !== undefined) input.easing = parseEase(input.easing);
    }
    function readOptions(value, animate) {
        const numeric = value != null && !isObject(value);
        const input = numeric ? {__proto__:null} : dict(value);
        const t = numeric ? {__proto__:null,duration:+value} : readTiming(input);
        const result = {__proto__:null, timing:{__proto__:null, ...defaultTiming, ...t},
            composite:"replace", iterationComposite:"replace", pseudoElement:null, id:""};
        let v;
        if ((v = input.composite) !== undefined) result.composite = choice(v,composites);
        if ((v = input.iterationComposite) !== undefined) result.iterationComposite = choice(v,iterations);
        if ((v = input.pseudoElement) != null) result.pseudoElement = domString(v);
        if (animate) {
            if ((v = input.id) !== undefined) result.id = domString(v);
            if ((v = input.timeline) !== undefined) {
                if (v !== null) timelineOf(v);
                result.timeline = v;
            }
        }
        return result;
    }
    function pseudoSelector(value) {
        if (value == null) return null;
        value = apply(lower,domString(value),[]);
        // #pseudo-element-parsing only accepts supported pseudo-elements.
        if (value === ":before" || value === ":after" ||
            value === ":first-line" || value === ":first-letter") value = ":" + value;
        if (!apply(includes, ["::before","::after","::first-line","::first-letter",
            "::marker","::placeholder","::backdrop","::details-content","::selection",
            "::slider-thumb","::slider-track","::slider-fill","::picker(select)","::picker-icon","::checkmark","::file-selector-button",
            "::picker(select)::before","::picker(select)::after"], [value]))
            throw new DOMException("Invalid target pseudo-element", "SyntaxError");
        return value;
    }
    // #the-active-duration. Either zero operand wins over infinity.
    function duration(t) { return t.duration === "auto" ? 0 : t.duration; }
    function activeDuration(t) { return t.iterations && duration(t) ? t.iterations * t.duration : 0; }
    function endTime(t) { return max(t.delay + activeDuration(t) + t.endDelay,0); }
    function effectEnd(a) { return a.effect ? endTime(a.effect.timing) : 0; }

    // #animation-effect-phases-and-states through #the-iteration-progress.
    // Keep local times in milliseconds and distinguish the two sides of an
    // exact iteration boundary, including a negative playback rate.
    function computed(effect, local, inclusive = false) {
        const t = effect.timing, span = duration(t), active = activeDuration(t);
        const end = max(0, t.delay + active + t.endDelay);
        const startAt = max(0, min(t.delay, end));
        const stopAt = max(0, min(t.delay + active, end));
        const reverse = effect.animation && effect.animation.rate < 0;
        const before = local !== null && (local < startAt || (!inclusive && reverse && local === startAt));
        const after = local !== null && (local > stopAt || (!inclusive && !reverse && local === stopAt));
        const fill = t.fill === "auto" ? "none" : t.fill;
        const result = {__proto__:null, phase:local === null ? "idle" : before ? "before" : after ? "after" : "active",
            progress:null, currentIteration:null, activeDuration:active, endTime:end, localTime:local,
            duration:span, fill};
        if (local === null || before && fill !== "backwards" && fill !== "both" ||
            after && fill !== "forwards" && fill !== "both") return result;
        const elapsed = before ? max(local - t.delay,0) : after ?
            max(0,min(local - t.delay,active)) : local - t.delay;
        const overall = (span ? elapsed / span : before ? 0 : t.iterations) + t.iterationStart;
        let fraction = (overall === Infinity ? t.iterationStart : overall) % 1;
        if (fraction === 0 && !before && elapsed === active && t.iterations !== 0) fraction = 1;
        const index = after && t.iterations === Infinity ? Infinity : floor(overall) - (fraction === 1 ? 1 : 0);
        const backwards = t.direction === "reverse" || index !== Infinity &&
            (t.direction === "alternate" && index % 2 === 1 ||
             t.direction === "alternate-reverse" && index % 2 === 0);
        result.currentIteration = index;
        result.progress = ease(t.easing,backwards ? 1 - fraction : fraction,backwards ? after : before);
        return result;
    }
    function timingResult(effect) {
        const a = effect.animation;
        const t = computed(effect, a ? currentTime(a) : null);
        return {...effect.timing, startTime:0, duration:t.duration, fill:t.fill, activeDuration:t.activeDuration,
            currentIteration:t.currentIteration, endTime:t.endTime, localTime:t.localTime, progress:t.progress};
    }
    // #processing-a-keyframes-argument. Read the iterator once. In
    // particular, an inherited iterator can distinguish the two forms.
    function sequence(input, method, convert) {
        if (typeof method !== "function") invalid();
        const iter = apply(method, input, []);
        if (!isObject(iter)) invalid();
        const next = iter.next, result = [];
        for (;;) {
            const step = apply(next,iter,[]);
            if (!isObject(step)) invalid();
            if (step.done) return result;
            apply(push,result,[convert(step.value)]);
        }
    }
    function values(input, convert) {
        const method = isObject(input) ? input[iterator] : undefined;
        return method == null ? [convert(input)] : sequence(input, method, convert);
    }
    function codepointOrder(a,b) {
        for (let i=0, j=0; i<a.length && j<b.length;) {
            const x = apply(pointAt,a,[i]), y = apply(pointAt,b,[j]);
            if (x !== y) return x-y;
            i += x > 65535 ? 2 : 1;
            j += y > 65535 ? 2 : 1;
        }
        return a.length - b.length;
    }
    function rawFrame(input, lists) {
        const object = dict(input);
        const c = object.composite;
        const composite = c === undefined ? (lists ? [] : "auto") :
            lists ? values(c,readComposite) : readComposite(c);
        const e = object.easing;
        const easing = e === undefined ? (lists ? [] : "linear") :
            lists ? values(e,domString) : domString(e);
        const o = object.offset;
        const offset = o === undefined ? (lists ? [] : null) :
            lists ? values(o,optionalTime) : optionalTime(o);
        const properties = {__proto__:null};
        const names = keys(object);
        apply(sort,names,[codepointOrder]);
        for (let i=0; i<names.length; ++i) {
            const idl = names[i];
            if (idl === "offset" || idl === "composite" || idl === "easing") continue;
            const css = host("property",null,idl);
            if (css === null) continue;
            const raw = object[idl];
            properties[idl] = [css, lists ? values(raw,domString) : domString(raw)];
        }
        return {__proto__:null, composite,easing,offset,properties};
    }
    // #computing-keyframes. A single automatic keyframe is at the end.
    function distribute(frames) {
        const n = frames.length;
        if (!n) return;
        let previous = 0;
        for (let i=0; i<n; ++i) {
            const f = frames[i];
            if (f.offset !== null) {
                if (f.offset < previous || f.offset > 1) invalid();
                previous = f.offset;
            }
            f.computedOffset = f.offset;
        }
        if (n > 1 && frames[0].offset === null) frames[0].computedOffset = 0;
        if (frames[n-1].offset === null) frames[n-1].computedOffset = 1;
        let left = 0;
        for (let i=1; i<n; ++i) {
            const end = frames[i].computedOffset;
            if (end === null) continue;
            const start = frames[left].computedOffset;
            for (let j=left+1; j<i; ++j)
                frames[j].computedOffset = start + (end-start)*(j-left)/(i-left);
            left = i;
        }
    }
    function processFrames(input) {
        if (input == null) return [];
        if (!isObject(input)) invalid();
        let frames, easings;
        const method = input[iterator];
        if (method != null) {
            frames = sequence(input,method,item=>rawFrame(item,false));
        } else {
            // Space each property's list independently. Merge equal
            // positions before assigning offsets, easing and composite.
            const index = new Map();
            const f = rawFrame(input,true);
            const props = keys(f.properties);
            frames = [];
            easings = f.easing;
            for (let i=0; i<props.length; ++i) {
                const name = props[i], pair = f.properties[name];
                const list = pair[1];
                for (let j=0; j<list.length; ++j) {
                    const at = list.length === 1 ? 1 : j/(list.length-1);
                    let frame = apply(get,index,[at]);
                    if (frame === undefined) {
                        frame = {__proto__:null,computedOffset:at,properties:{__proto__:null}};
                        apply(set,index,[at,frame]);
                        apply(push,frames,[frame]);
                    }
                    frame.properties[name] = [pair[0],list[j]];
                }
            }
            apply(sort,frames,[(a,b)=>a.computedOffset-b.computedOffset]);
            for (let i=0; i<frames.length; ++i) {
                const frame = frames[i];
                frame.offset = i < f.offset.length ? f.offset[i] : null;
                frame.composite = f.composite.length ? f.composite[i%f.composite.length] : "auto";
                frame.easing = easings.length ? easings[i%easings.length] : "linear";
            }
        }
        distribute(frames);
        // Wait until after every author getter to parse the values. Invalid
        // property values are ignored. Invalid easings reject the whole set.
        for (let i=0; i<frames.length; ++i) {
            const f = frames[i], pairs = f.properties;
            for (const name in pairs) {
                const pair = pairs[name];
                const value = host("component",null,pair[0],pair[1]);
                if (value === null) delete pairs[name];
                else pair[1] = value;
            }
            f.easing = parseEase(f.easing);
        }
        if (easings) for (let i=frames.length; i<easings.length; ++i) parseEase(easings[i]);
        return frames;
    }
    function publicFrames(frames) {
        const result = [];
        for (let i=0; i<frames.length; ++i) {
            const f = frames[i];
            const out = {offset:f.offset, computedOffset:f.computedOffset, easing:f.easing, composite:f.composite};
            for (const key in f.properties)
                define(out,key,{value:f.properties[key][1], configurable:true, enumerable:true, writable:true});
            apply(push,result,[out]);
        }
        return result;
    }

    const internal = {__proto__:null};
    class AnimationEffect {
        constructor(...args) { if (args[0] !== internal) invalid(); }
        getTiming() { return {...effectOf(this).timing}; }
        getComputedTiming() { return timingResult(effectOf(this)); }
        updateTiming(timing = undefined) {
            const effect = effectOf(this);
            const change = readTiming(dict(timing));
            validateTiming(change);
            if (effect.animation && effect.animation.css) {
                const css=effect.animation.css;
                css.timingOverrides={__proto__:null,...css.timingOverrides,...change};
            }
            effect.timing = {__proto__:null, ...effect.timing, ...change};
            effectChanged(effect);
        }
    }
    class KeyframeEffect extends AnimationEffect {
        constructor(target, ...args) {
            super(internal);
            let state;
            if (arguments.length === 1) {
                const source = effectOf(target);
                // The normalized timing and frame tables are immutable
                // snapshots. Replacing either on a copy cannot edit the source.
                state = {__proto__:null, target:source.target, timing:source.timing,
                    pseudo:source.pseudo, frames:source.frames, composite:source.composite,
                    iterationComposite:source.iterationComposite};
            } else {
                target = element(target);
                if (args[0] != null && !isObject(args[0])) invalid();
                const options = args[2] === internal ? args[1] : readOptions(args[1],false);
                const pseudo = pseudoSelector(options.pseudoElement);
                validateTiming(options.timing);
                state = {__proto__:null,target,pseudo,timing:options.timing, composite:options.composite,
                    iterationComposite:options.iterationComposite,frames:processFrames(args[0])};
            }
            state.object = this;
            state.animation = null;
            internalsFor(this).animationEffect = state;
        }
        get target() { return effectOf(this).target; }
        set target(value) {
            const e = effectOf(this), next = element(value);
            if (e.target !== next) { e.target = next; effectChanged(e,"target"); }
        }
        get pseudoElement() { return effectOf(this).pseudo; }
        set pseudoElement(value) {
            const e = effectOf(this), next = pseudoSelector(value);
            if (e.pseudo !== next) { e.pseudo = next; effectChanged(e,"target"); }
        }
        get composite() { return effectOf(this).composite; }
        set composite(value) {
            const e = effectOf(this);
            e.composite = choice(value,composites);
            effectChanged(e,"composite");
        }
        get iterationComposite() { return effectOf(this).iterationComposite; }
        set iterationComposite(value) {
            const e = effectOf(this);
            e.iterationComposite = choice(value,iterations);
            effectChanged(e,"iteration");
        }
        getKeyframes() {
            const e=effectOf(this), css=e.animation && e.animation.css;
            // #dom-keyframeeffect-getkeyframes. Generated endpoints are
            // live only while associated with the original CSS animation.
            if (css && css.source && !css.keyframesOverride && !css.effectOverride && e.target) {
                const source=host("computed-frames:"+(e.pseudo || ""),nodeIds.get(e.target),
                                  css.source,css.defaultEasing);
                if (source!==null) return publicFrames(declaredFrames(parse(source)));
            }
            return publicFrames(e.frames);
        }
        setKeyframes(keyframes) {
            const e = effectOf(this);
            if (!arguments.length) invalid();
            e.frames = processFrames(keyframes);
            effectChanged(e,"keyframes");
        }
    }
    // #the-animationtimeline-interface. A document's default timeline
    // persists through document.open(). Discarding the Document makes
    // the associated timeline inactive, even through retained references.
    function clock(timeline) {
        if (!timeline) return null;
        const state = timelineOf(timeline);
        return state.time();
    }
    function defaultTimeline(doc) {
        const slots = internalsFor(doc);
        if (slots.defaultTimeline) return slots.defaultTimeline;
        const realm = slots.documentRealm && trustOf(slots.documentRealm);
        if (realm && realm !== trust && realm.webAnimations)
            return realm.webAnimations.timeline(doc);
        return slots.defaultTimeline = new DocumentTimeline(internal, doc);
    }
    class AnimationTimeline {
        constructor(...args) { if (args[0] !== internal) invalid(); }
        get currentTime() { return clock(this); }
        get duration() { timelineOf(this); return null; }
        play(effect = null) {
            timelineOf(this);
            const animation = new Animation(effect,this);
            play(animationOf(animation),true);
            return animation;
        }
    }
    class DocumentTimeline extends AnimationTimeline {
        constructor(options = undefined, doc = undefined) {
            super(internal);
            const privateInit = options === internal;
            if (!privateInit) doc = g.document;
            const v = privateInit ? 0 : dict(options).originTime;
            const origin = v === undefined ? 0 : number(v);
            internalsFor(this).animationTimeline = {__proto__:null, doc, origin, scheduler,
                time:() => documentFullyActive(doc) ? trust.documentTimelineTime() - origin : null};
        }
    }
    class AnimationPlaybackEvent extends Event {
        constructor(type, init = undefined) {
            if (!arguments.length) invalid();
            type = domString(type);
            init = dict(init);
            super(type,init);
            internalsFor(this).animationPlayback = {__proto__:null,
                currentTime:optionalTime(init.currentTime),timelineTime:optionalTime(init.timelineTime)};
        }
        get currentTime() { return brand(this,"animationPlayback").currentTime; }
        get timelineTime() { return brand(this,"animationPlayback").timelineTime; }
    }
    const promiseThen = Promise.prototype.then;
    function deferred() {
        const d = {__proto__:null};
        d.promise = new Promise((resolve,reject)=>{d.resolve=resolve; d.reject=reject;});
        return d;
    }
    function abort(d) {
        apply(promiseThen,d.promise,[undefined,()=>{}]);
        d.reject(new DOMException("The animation was canceled", "AbortError"));
    }
    function currentTime(a,ignoreHold=false) {
        if (!ignoreHold && a.hold !== null) return a.hold;
        if (a.start === null) return null;
        const now = clock(a.timeline);
        return now === null ? null : (now-a.start)*a.rate + 0;
    }
    function effectiveRate(a) { return a.pendingRate === null ? a.rate : a.pendingRate; }
    function applyRate(a) {
        if (a.pendingRate !== null) {
            a.rate = a.pendingRate;
            a.pendingRate = null;
        }
    }
    function playState(a) {
        if (a.start === null && a.hold === null && !a.pending) return "idle";
        if (a.pending === "pause" || (a.start === null && !a.pending)) return "paused";
        const t = currentTime(a), rate = effectiveRate(a);
        if (t !== null && (rate > 0 && t >= effectEnd(a) || rate < 0 && t <= 0)) return "finished";
        return "running";
    }
    function setPending(a, task) {
        if (!a.pending) a.ready = deferred();
        a.pending = task;
        // #waiting-for-the-associated-effect. Work submitted during
        // a rendering update can use this very frame as its first image.
        // Hold that ready time until the asynchronous play task runs.
        a.readyAt = readyTime(a);
    }
    function readyTime(a) {
        return a.pending === "play" && a.timeline && timelineOf(a.timeline).scheduler.inFrame()
            ? clock(a.timeline) : null;
    }
    function ready(a) {
        a.pending = null;
        a.ready.resolve(a.object);
    }
    // #updating-the-finished-state. Keep the unconstrained time
    // separate from the hold imposed by reaching an endpoint.
    function notify(a) {
        a.finishQueued = false;
        if (a.notified || playState(a) !== "finished") return;
        a.notified = true;
        a.finished.resolve(a.object);
        queuePlayback(a,"finish");
    }
    function changed(a, seek = false, synchronous = false) {
        const raw = currentTime(a,!seek), end = effectEnd(a);
        if (raw !== null && a.start !== null && !a.pending) {
            if (a.rate > 0 && raw >= end) {
                a.hold = seek ? raw : max(a.previous === null ? end : a.previous,end);
            } else if (a.rate < 0 && raw <= 0) {
                a.hold = seek ? raw : min(a.previous === null ? 0 : a.previous,0);
            } else if (a.rate !== 0) {
                const now = clock(a.timeline);
                if (now !== null) {
                    if (seek && a.hold !== null) a.start = now - a.hold/a.rate;
                    a.hold = null;
                }
            }
        }
        a.previous = currentTime(a);
        const state = playState(a);
        if (state === "finished" && !a.notified) {
            if (synchronous) notify(a);
            else if (!a.finishQueued) {
                a.finishQueued = true;
                promiseJob(()=>{ if (a.finishQueued) notify(a); });
            }
        } else if (state !== "finished" && a.notified) {
            a.notified = false;
            a.finished = deferred();
        }
        sync(a,state);
    }
    function associate(a,effect) {
        if (a.effect === effect) return;
        if (a.css) {a.css.effectOverride=true;a.css.custom=true;}
        if (effect && effect.animation) associate(effect.animation,null);
        if (a.effect) a.effect.animation = null;
        a.effect = effect;
        a.readyAt = readyTime(a);
        if (effect) effect.animation = a;
        a.dirty = true;
        changed(a);
    }
    function effectChanged(e,kind) {
        if (!e.animation) return;
        const css=e.animation.css;
        if (css && kind) {
            if (kind==="keyframes") css.keyframesOverride=true;
            if (kind==="composite") css.compositeOverride=true;
            css.custom=true;
        }
        e.animation.dirty = true;
        changed(e.animation);
    }
    function seek(a,t,silent=false) {
        if (t === null) {
            if (currentTime(a) !== null) invalid();
            return;
        }
        const now = clock(a.timeline);
        if (a.hold !== null || a.start === null || now === null || a.rate === 0) a.hold = t;
        else a.start = now - t/a.rate;
        if (now === null) a.start = null;
        a.previous = null;
        if (silent) return;
        if (a.pending === "pause") {
            a.hold = t;
            applyRate(a);
            a.start = null;
            ready(a);
        }
        changed(a,true);
    }
    function setStart(a,t) {
        if (clock(a.timeline) === null && t !== null) a.hold = null;
        const current = currentTime(a);
        applyRate(a);
        a.start = t;
        if (t === null) a.hold = current;
        else if (a.rate !== 0) a.hold = null;
        if (a.pending) ready(a);
        changed(a,true);
    }
    function cannotPlay() {
        throw new DOMException("The animation cannot reach that boundary", "InvalidStateError");
    }
    // #playing-an-animation-section and #pausing-an-animation-section.
    // Pending tasks share one ready promise until the next sample.
    function play(a, rewind) {
        const t = currentTime(a), rate = effectiveRate(a), end = effectEnd(a);
        const abortPause = a.pending === "pause";
        let at = null;
        if (rewind) {
            if (rate >= 0 && (t === null || t < 0 || t >= end)) at = 0;
            if (rate < 0 && (t === null || t <= 0 || t > end)) {
                if (end === Infinity) cannotPlay();
                at = end;
            }
        }
        if (at === null && a.start === null && t === null) at = 0;
        if (at !== null) a.hold = at;
        if (a.hold !== null) a.start = null;
        if (a.hold === null && !abortPause && a.pendingRate === null) return;
        setPending(a,"play");
        changed(a);
    }
    function pause(a) {
        if (playState(a) === "paused") return;
        if (currentTime(a) === null) {
            if (a.rate < 0 && effectEnd(a) === Infinity) cannotPlay();
            a.hold = a.rate < 0 ? effectEnd(a) : 0;
        }
        setPending(a,"pause");
        changed(a);
    }
    function advance(a) {
        if (a.pending) {
            const at = a.readyAt === null ? clock(a.timeline) : a.readyAt;
            if (at === null) return;
            if (a.pending === "pause") {
                if (a.start !== null && a.hold === null) a.hold = (at-a.start)*a.rate;
                applyRate(a);
                a.start = null;
            } else if (a.hold !== null || a.pendingRate !== null) {
                const t = a.hold !== null ? a.hold : (at-a.start)*a.rate;
                applyRate(a);
                a.start = a.rate === 0 ? at : at - t/a.rate;
                a.hold = a.rate === 0 ? t : null;
            }
            ready(a);
        }
        changed(a);
    }
    function cancel(a) {
        styleCancel(a);
        if (playState(a) !== "idle") {
            if (a.pending) {
                a.pending = null;
                applyRate(a);
                abort(a.ready);
                a.ready = deferred();
                a.ready.resolve(a.object);
            }
            abort(a.finished);
            a.finished = deferred();
            a.notified = false;
            a.finishQueued = false;
            queuePlayback(a,"cancel");
        }
        a.start = a.hold = a.previous = null;
        sync(a,"idle");
    }
    function finish(a) {
        const rate = effectiveRate(a), end = effectEnd(a);
        if (!rate || rate > 0 && end === Infinity) cannotPlay();
        applyRate(a);
        const limit = rate > 0 ? end : 0;
        seek(a,limit,true);
        const now = clock(a.timeline);
        if (a.start === null && now !== null) a.start = now-limit/rate;
        if (a.pending && a.start !== null) {
            if (a.pending === "pause") a.hold = null;
            ready(a);
        }
        changed(a,true,true);
    }
    function adjustRate(a,rate) {
        const state = playState(a);
        a.pendingRate = rate;
        if (a.pending) return;
        if (state === "idle" || state === "paused" || currentTime(a) === null) {
            applyRate(a);
            changed(a);
        } else if (state === "finished") {
            const now = clock(a.timeline);
            a.start = rate === 0 ? now : now - currentTime(a,true)/rate;
            applyRate(a);
            changed(a);
        } else play(a,false);
    }
    class Animation extends EventTarget {
        constructor(effect = null, timeline = undefined) {
            super();
            const input = effect === null ? null : effectOf(effect);
            if (timeline === undefined) timeline = defaultTimeline(g.document);
            else if (timeline !== null) timelineOf(timeline);
            const a = {__proto__:null, object:this, effect:null, timeline, start:null, hold:null, previous:null,
                rate:1, pendingRate:null, pending:null, id:"", replace:"active", notified:false,
                finishQueued:false, ready:deferred(), finished:deferred(), dirty:true, order:++agent.next,
                registered:null, scheduled:null};
            internalsFor(this).animationState = a;
            a.ready.resolve(this);
            associate(a,input);
        }
        get id() { return animationOf(this).id; }
        set id(value) { animationOf(this).id = domString(value); }
        get effect() { const e = animationOf(this).effect; return e && e.object; }
        set effect(value) { associate(animationOf(this),value == null ? null : effectOf(value)); }
        get timeline() { return animationOf(this).timeline; }
        set timeline(value) {
            const a = animationOf(this);
            if (value == null) value = null;
            else timelineOf(value);
            if (a.timeline === value) return;
            a.timeline = value;
            a.readyAt = readyTime(a);
            if (a.start !== null) a.hold = null;
            changed(a);
        }
        get startTime() { return animationOf(this).start; }
        set startTime(value) {
            const a=animationOf(this), time=optionalTime(value), old=playState(a);
            setStart(a,time);
            if (a.css && (old==="paused")!==(playState(a)==="paused")) a.css.playOverride=true;
        }
        get currentTime() { return currentTime(animationOf(this)); }
        set currentTime(value) {
            // CSS Transitions 2 §Requirements on pending style changes.
            // A seek is a write. Keep it in the pending style change
            // until a state read or rendering update needs the result.
            seek(brand(this,"animationState"),optionalTime(value));
        }
        get playbackRate() { return animationOf(this).rate; }
        set playbackRate(value) {
            const a = animationOf(this), rate = number(value);
            const previous = currentTime(a);
            a.pendingRate = null;
            a.rate = rate;
            if (a.timeline && previous !== null) seek(a,previous);
            else changed(a,true);
        }
        get playState() { return playState(animationOf(this)); }
        get replaceState() { return animationOf(this).replace; }
        get pending() { return animationOf(this).pending !== null; }
        get ready() {
            try { return animationOf(this).ready.promise; }
            catch (error) { return new Promise((_,reject)=>reject(error)); }
        }
        get finished() {
            // A seek on a sibling isn't a style read. Expose the current
            // promise until the next sample actually cancels this effect.
            try {
                const a=brand(this,"animationState");
                if (a.css) a.css.refresh(false);
                return a.finished.promise;
            }
            catch (error) { return new Promise((_,reject)=>reject(error)); }
        }
        get overallProgress() {
            const a = animationOf(this), t = currentTime(a);
            if (!a.effect || t === null) return null;
            const end = effectEnd(a);
            return !end ? (t < 0 ? 0 : 1) : end === Infinity ? 0 : min(1,max(t/end,0));
        }
        cancel() { cancel(animationOf(this)); }
        finish() { finish(animationOf(this)); }
        play() {
            const a=animationOf(this);
            play(a,true);
            if (a.css) a.css.playOverride=true;
        }
        pause() {
            const a=animationOf(this);
            pause(a);
            if (a.css) a.css.playOverride=true;
        }
        updatePlaybackRate(playbackRate) {
            const a = animationOf(this);
            if (!arguments.length) invalid();
            adjustRate(a,number(playbackRate));
        }
        reverse() {
            const a = animationOf(this);
            if (clock(a.timeline) === null) cannotPlay();
            const old = a.pendingRate, state=playState(a);
            a.pendingRate = -effectiveRate(a) || 0;
            try { play(a,true); }
            catch (error) { a.pendingRate = old; throw error; }
            if (a.css && (state==="paused")!==(playState(a)==="paused")) a.css.playOverride=true;
        }
        persist() {
            const a = animationOf(this);
            a.replace = "persisted";
            sync(a,playState(a));
        }
        commitStyles() { commit(animationOf(this)); }
    }
    for (const name of ["finish","cancel","remove"])
        define(Animation.prototype,"on"+name,{configurable:true, enumerable:true,
            get() { animationOf(this); return getEventHandlerAttribute(this,name); },
            set(value) { animationOf(this); setEventHandlerAttribute(this,name,value); }});
    for (const C of [AnimationEffect,KeyframeEffect,AnimationTimeline,DocumentTimeline,
        AnimationPlaybackEvent,Animation]) expose(C);

    const agent = internalsFor(api.shared).animations ||= {__proto__:null,next:0,
        targets:new Set(), count:0, sweep:128, waiting:0, inactive:new Set(), adoptionPending:false};
    const deref = WeakRef.prototype.deref;
    function eachTarget(fn) {
        apply(each,agent.targets,[ref=>{
            const target = apply(deref,ref,[]);
            if (target) fn(target);
            else {
                apply(remove,agent.targets,[ref]);
                --agent.count;
            }
        }]);
    }
    function addTarget(target,a) {
        const slots = internalsFor(target);
        if (!slots.targetAnimations) {
            // A detached target can disappear along with all its paused
            // effects. Sweep the weak index on lookup and amortize cleanup
            // on pages that never ask for subtree animations.
            if (agent.count >= agent.sweep) {
                eachTarget(()=>{});
                agent.sweep = max(128,agent.count*2);
            }
            const ref = new WeakRef(target);
            slots.targetAnimations = {__proto__:null,ref, entries:new Set(),count:0};
            apply(add,agent.targets,[ref]);
            ++agent.count;
        }
        const bucket = slots.targetAnimations;
        apply(add,bucket.entries,[a]);
        ++bucket.count;
    }
    function removeTarget(target,a) {
        const slots = internalsOf(target), bucket = slots.targetAnimations;
        if (!bucket || !apply(remove,bucket.entries,[a])) return;
        if (--bucket.count) return;
        apply(remove,agent.targets,[bucket.ref]);
        --agent.count;
        slots.targetAnimations = null;
    }
    function relevant(a,timing) {
        return a.replace !== "removed" && (timing.progress !== null ||
            timing.phase === "before" && a.rate > 0 || timing.phase === "after" && a.rate < 0);
    }
    function list(root,subtree,pseudo) {
        const found = [], rootId = nodeIds.get(root);
        const doc=nodeDocumentForRegistry(root);
        const receiver=doc && trustOf(internalsOf(doc).documentRealm);
        if (doc && documentFullyActive(doc))
            (receiver && receiver.webAnimations || trust.webAnimations).refresh(root,subtree ? 1 : 0);
        function collect(target) {
            const bucket = internalsOf(target).targetAnimations;
            if (bucket) apply(each,bucket.entries,[a=>{
                if (pseudo !== null || !subtree) {
                    if (a.effect.pseudo !== pseudo || root !== target) return;
                }
                apply(push,found,[a]);
            }]);
        }
        if (!subtree || pseudo !== null) collect(root);
        else eachTarget(target=>{
            if (root === target || __dom_contains(rootId,nodeIds.get(target))) collect(target);
        });
        apply(sort,found,[order]);
        for (let i=0; i<found.length; ++i) found[i] = found[i].object;
        return found;
    }
    function animateTarget(target,input,options) {
        const effect = new KeyframeEffect(target,input,options,internal);
        const timeline = options.timeline === undefined ?
            defaultTimeline(nodeDocumentForRegistry(target)) : options.timeline;
        const animation = new Animation(effect,timeline);
        const a = animationOf(animation);
        a.id = options.id;
        play(a,true);
        return animation;
    }
    function method(proto,fn) {
        define(proto,fn.name,{value:fn, configurable:true,enumerable:true,writable:true});
    }
    method(Element.prototype,{animate(keyframes,options=undefined) {
        if (!element(this) || !arguments.length || keyframes != null && !isObject(keyframes)) invalid();
        const init = readOptions(options,true);
        const realm = internalsOf(nodeDocumentForRegistry(this)).documentRealm;
        const receiver = realm && trustOf(realm);
        return (receiver && receiver.webAnimations || trust.webAnimations).animate(this,keyframes,init);
    }}.animate);
    method(Element.prototype,{getAnimations(options=undefined) {
        if (!element(this)) invalid();
        const input = dict(options), value = input.pseudoElement;
        const name = value == null ? null : domString(value);
        return list(this,!!input.subtree,pseudoSelector(name));
    }}.getAnimations);
    function checkRoot(root,kind) {
        const id = nodeIds.get(root);
        if (id === undefined || __dom_node_type(id) !== kind) invalid();
    }
    method(Document.prototype,{getAnimations() {
        checkRoot(this,9);
        return list(this,true,null);
    }}.getAnimations);
    method(ShadowRoot.prototype,{getAnimations() {
        checkRoot(this,11);
        return list(this,true,null);
    }}.getAnimations);
    define(Document.prototype,"timeline",{enumerable:true,configurable:true,
        get() { checkRoot(this,9); return defaultTimeline(this); }});
    // CSS Animations 2 #the-CSSAnimation-interface and CSS Transitions 2
    // #the-CSSTransition-interface. The style engine owns the declarations
    // and their identity. Only materialize wrappers when script asks.
    class CSSAnimation extends Animation {
        constructor(...args) {
            if (args[0] !== internal) invalid();
            super(args[1],args[2]);
            internalsFor(this).cssAnimationName = args[3];
        }
        get animationName() { return brand(this,"cssAnimationName"); }
    }
    class CSSTransition extends Animation {
        constructor(...args) {
            if (args[0] !== internal) invalid();
            super(args[1],args[2]);
            internalsFor(this).transitionProperty = args[3];
        }
        get transitionProperty() { return brand(this,"transitionProperty"); }
    }
    expose(CSSAnimation);
    expose(CSSTransition);
    const observed = new Map(), mapDelete=Map.prototype.delete;
    let observing = false, observedEpoch = -1, observations = 0, boxBoundary = false;
    const upper=String.prototype.toUpperCase;
    function attributeName(css) {
        if (css === "float") return "cssFloat";
        if (css === "offset") return "cssOffset";
        if (css[0] === "-" && css[1] === "-") return css;
        let idl = "";
        for (let i=0; i<css.length; ++i) {
            if (css[i]==="-" && i+1<css.length) idl+=apply(upper,css[++i],[]);
            else idl+=css[i];
        }
        return idl;
    }
    function declaredFrames(input) {
        const frames = [];
        for (let i=0; i<input.length; ++i) {
            const row = input[i], pairs = row[3], properties = {__proto__:null};
            for (let j=0; j<pairs.length; ++j) {
                const pair = pairs[j];
                properties[attributeName(pair[0])] = pair;
            }
            apply(push,frames,[{__proto__:null,offset:row[0],computedOffset:row[0],
                easing:row[1],composite:row[2],properties}]);
        }
        return frames;
    }
    function pseudoRank(p) {
        return p === "" ? 0 : p === "::marker" ? 1 : p === "::before" ? 2 : p === "::after" ? 4 : 3;
    }
    // #animation-composite-order. Within one owner, transitions use the
    // transition generation and property, animations the coordinated index.
    function declaredOrder(x,y) {
        if (x.kind !== y.kind) return x.kind-y.kind;
        if (x.owner !== y.owner) {
            const relation=__dom_position(nodeIds.get(x.owner),nodeIds.get(y.owner));
            if (!(relation & 1)) return relation & 4 ? -1 : 1;
            if (x.tree !== y.tree) return x.tree-y.tree;
        }
        if (x.pseudo !== y.pseudo)
            return pseudoRank(x.pseudo)-pseudoRank(y.pseudo) || codepointOrder(x.pseudo,y.pseudo);
        return x.position-y.position || codepointOrder(x.name,y.name);
    }
    function owned(a) { return a.css && a.css.owner ? a.css : null; }
    function order(a,b) {
        const x=owned(a),y=owned(b);
        if (x && y) return declaredOrder(x,y) || a.order-b.order;
        if (x || y) return x ? -1 : 1;
        return a.order-b.order;
    }
    function applyDeclaration(a,record,initial) {
        const css=a.css, e=a.effect;
        css.seen=observations;
        css.tree=record.tree;
        css.position=record.position;
        if (e && !css.effectOverride) {
            const t=record.timing;
            if (t.iterations === null) t.iterations = Infinity;
            e.timing={__proto__:null,...defaultTiming,...t,...css.timingOverrides};
            if (!css.compositeOverride) e.composite=record.composite || "replace";
            if (!css.keyframesOverride) {
                css.source=record.source;
                css.defaultEasing=record.defaultEasing;
                e.frames=declaredFrames(record.source ? parse(record.source) : record.frames);
                css.displays=false;
                if (css.kind!==0) for (let i=0;i<e.frames.length;++i) {
                    if (e.frames[i].properties.display!==undefined) { css.displays=true; break; }
                }
            }
        }
        if (initial) {
            const local=record.local;
            if (record.pending) {
                a.hold=local;
                setPending(a,record.running ? "play" : "pause");
            } else if (record.running) {
                const now=clock(a.timeline);
                if (now===null) a.hold=local;
                else a.start=now-local;
            } else a.hold=local;
        }
        if (!initial && css.running !== record.running && !css.playOverride) {
            if (record.running) play(a,false);
            else pause(a);
        }
        css.running=record.running;
        if (initial || css.custom) a.dirty=true;
        changed(a);
    }
    function bindDeclaration(record) {
        const owner=api.wrap(record.node);
        if (!owner) return;
        const effect=new KeyframeEffect(owner,null);
        const e=effectOf(effect);
        e.pseudo=record.pseudo || null;
        const C=record.class === 0 ? CSSTransition : CSSAnimation;
        const animation=new C(internal,effect,defaultTimeline(nodeDocumentForRegistry(owner)),record.name);
        const a=animationOf(animation);
        a.css={__proto__:null,kind:record.class,owner,pseudo:record.pseudo,name:record.name,
            uid:record.uid,phase:record.phase,iteration:0,timingOverrides:{__proto__:null},refresh:flushChanges};
        apply(set,observed,[record.uid,a]);
        applyDeclaration(a,record,true);
        if (record.phase === "active") a.css.iteration=computed(e,currentTime(a)).currentIteration;
    }
    let listenerEpoch = -1;
    function observeEvents() {
        const epoch=__dom_epoch();
        if (listenerEpoch===epoch) return;
        listenerEpoch=epoch;
        refresh(g.document,2);
    }
    // A paused CSS effect has no ticking deadline. A style mutation
    // still needs a rendering checkpoint to discover cancellation.
    function needsStyleUpdate() {
        return api.frames.webObserved && observedEpoch !== __dom_epoch();
    }
    function flushChanges(includeSeeks = true) {
        if (observing || !(includeSeeks && boxBoundary || needsStyleUpdate())) return;
        refresh(g.document,-1);
    }
    function refresh(root,mode) {
        if (observing) return;
        observing=true;
        try {
            const input=host("declarations:",nodeIds.get(root),mode);
            if (input === null) return;
            const records=parse(input);
            observedEpoch=__dom_epoch();
            boxBoundary=false;
            ++observations;
            for (let i=0; i<records.length; ++i) {
                const record=records[i];
                if (typeof record==="number") {
                    const unchanged=apply(get,observed,[record]);
                    if (unchanged) unchanged.css.seen=observations;
                    continue;
                }
                if (record.retired!==undefined) {
                    const old=apply(get,observed,[record.retired]);
                    if (old) old.css.retiredAt=api.eventTime(record.offset);
                    continue;
                }
                const a=apply(get,observed,[record.uid]);
                if (a) applyDeclaration(a,record,false);
                else bindDeclaration(record);
            }
            apply(mapEach,observed,[(a,uid)=>{
                if (a.css.seen===observations) return;
                apply(mapDelete,observed,[uid]);
                // CSS Transitions 1 #starting: complete transitions that
                // reached their end before canceling running transitions
                // on an element that has stopped generating boxes.
                // CSS Animations 2 #owning-element-section. A filled
                // effect is still in effect. Retiring its owner must
                // remove its contribution as well as the declaration.
                const ended=a.css.kind===0 || a.css.displays && a.css.progress===null;
                if (ended && playState(a)==="finished") styleFrame(a);
                else cancel(a);
                a.css.owner=null;
                a.css=null;
                a.dirty=true;
                a.appendOnPlay=true;
            }]);
            api.frames.webObserved=apply(descriptorOfMapSize,observed,[])!==0;
        } finally {observing=false;}
    }
    const descriptorOfMapSize=descriptor(Map.prototype,"size").get;

    function nativeEvents(input,kind) {
        const records=parse(input);
        for (let i=0; i<records.length; ++i) {
            const entry=records[i], record=entry[0], owner=api.wrap(record[0]);
            if (!owner) continue;
            const doc=nodeDocumentForRegistry(owner);
            const receiver=doc && trustOf(internalsOf(doc).documentRealm);
            (receiver && receiver.webAnimations || trust.webAnimations).queueNative(owner,record,kind,entry[1],entry[2],entry[3]);
        }
    }
    function queueNative(owner,record,kind,offset,position,tree) {
        const css={__proto__:null,kind,owner,name:record[1],pseudo:record[4],position,tree};
        const a={__proto__:null,css,order:0};
        const type=record[2];
        const init={__proto__:null,bubbles:true,elapsedTime:record[3],pseudoElement:css.pseudo};
        if (kind===0) init.propertyName=css.name;
        else init.animationName=css.name;
        const event=createTrustedEvent(kind===0 ? TransitionEvent : AnimationEvent,type,init);
        const cancel=type==="transitioncancel" || type==="animationcancel";
        scheduler.send({__proto__:null,a,when:api.eventTime(offset),cancel,
            send:()=>dispatch(owner,event,false)});
    }
    function eventOrder(x,y) {
        if (x.when!==y.when) return x.when-y.when;
        // Events at a shared boundary use the last ownership snapshot.
        // Queue cancellation of an old effect before a new effect starts.
        const rank=e=>e.playback ? -2 : e.cancel ? -1 : 0;
        return rank(x)-rank(y) || order(x.a,y.a);
    }
    // Script timing drives the original native endpoints unless script
    // replaced the effect, changed its target or supplied new keyframes.
    function drive(a,timing) {
        const css=a.css;
        if (!css) return false;
        const custom=css.custom || !a.effect;
        if (timing && timing.localTime!==null) {
            css.lastActive=timing.phase==="active" ? max(0,timing.localTime-a.effect.timing.delay) : 0;
        }
        const progress=!timing || custom && css.kind!==0 || a.replace==="removed" ? null : timing.progress;
        if (css.progress !== progress || css.substitute!==custom) {
            host((custom ? "substitute:" : "drive:")+css.pseudo,nodeIds.get(css.owner),css.uid,
                 css.kind===0 ? css.name : "",progress);
            if ((css.displays || css.kind===0 && (css.name==="display" || css.name==="overlay")) &&
                css.progress!==undefined && (progress===null || progress>=1 || css.progress===null || css.progress>=1))
                boxBoundary=true;
            css.progress=progress;
            css.substitute=custom;
        }
        // CSS Transitions 2 #reversing. Replacement keyframes on the
        // owning target still participate at the transition origin.
        if (custom && css.kind===0) {
            const e=a.effect;
            const same=e && e.target===css.owner && (e.pseudo || "")===(css.pseudo || "");
            const iteration=e && e.iterationComposite==="accumulate" ? timing.currentIteration : 0;
            if (a.dirty || css.ownEffect!==same || css.sampleIteration!==iteration) {
                if (same || css.replaced) {
                    const source=same ? definition(e,timing) : null;
                    css.replaced=host("transition-frames:"+css.pseudo,nodeIds.get(css.owner),
                        css.uid,css.name,source || "");
                    if (same && !source && !a.sampled) a.dirty=false;
                    if (css.replaced) {
                        if (a.sampled) host("update:"+a.pseudo,nodeIds.get(a.sampled),a.order,null,0);
                        a.sampled=null;
                        a.dirty=false;
                    }
                }
                css.ownEffect=same;
                css.sampleIteration=iteration;
            }
        }
        apply(add,styleChanges,[a]);
        schedule();
        return !custom || !!css.replaced;
    }

    // CSS Animations 2 and Transitions 2 #event-dispatch. Detect phase
    // changes once per rendering opportunity, after all script seeks.
    const styleChanges=new Set();
    const {AnimationEvent, TransitionEvent}=g;
    function eventOwner(a) {
        const css=owned(a);
        if (!css) return a;
        return {__proto__:null,order:a.order,css:{__proto__:null,owner:css.owner,
            kind:css.kind,pseudo:css.pseudo,name:css.name,position:css.position,tree:css.tree}};
    }
    function styleEvent(a,kind,elapsed,at) {
        const target=eventOwner(a), css=target.css, transition=css.kind===0;
        const init={__proto__:null,bubbles:true,animation:a.object,elapsedTime:elapsed/1000,pseudoElement:css.pseudo};
        if (transition) init.propertyName=css.name;
        else init.animationName=css.name;
        const event=createTrustedEvent(transition ? TransitionEvent : AnimationEvent,
            (transition ? "transition" : "animation")+kind,init);
        const now=clock(a.timeline);
        let when=now===null ? -Infinity : now+timelineOf(a.timeline).origin;
        if (kind==="cancel" && a.css.retiredAt!==undefined) when=a.css.retiredAt;
        if (kind!=="cancel" && now!==null && a.start!==null && a.rate && finite(at)) {
            // Compare CSS effects on the same clock as their native
            // cancellation records. Coarsen the time of the boundary
            // once, after applying the offset to the raw frame sample.
            const timeline=timelineOf(a.timeline);
            when=timeline.doc===g.document ? api.eventTime((a.start-now)+at/a.rate)
                : a.start+at/a.rate+timeline.origin;
        }
        scheduler.send({__proto__:null,when,a:target,cancel:kind==="cancel",
            send:()=>dispatch(css.owner,event,false)});
    }
    function styleCancel(a) {
        const css=owned(a);
        if (!css) return;
        if (css.phase!=="idle" && css.phase!=="after") {
            const time=currentTime(a), t=a.effect && a.effect.timing || defaultTiming;
            const elapsed=time===null ? (css.lastActive || 0) : max(0,min(time-t.delay,activeDuration(t)));
            styleEvent(a,"cancel",elapsed,null);
        }
        css.phase="idle";
        apply(remove,styleChanges,[a]);
    }
    function styleFrame(a) {
        apply(remove,styleChanges,[a]);
        const css=owned(a);
        if (!css) return;
        const transition=css.kind===0;
        if (!transition && a.pending) return;
        const prior=css.phase, local=currentTime(a);
        const t=a.effect ? a.effect.timing : defaultTiming;
        const active=activeDuration(t), start=max(0,min(-t.delay,active));
        const end=max(0,min(endTime(t)-t.delay,active));
        const timing=a.effect ? computed(a.effect,local) : null;
        let phase=timing ? timing.phase : local===null ? "idle" : local<0 ? "before" : "after";
        if (transition && timing && a.pending && (prior==="idle" || prior==="pending")) phase="pending";
        const index=timing && timing.currentIteration;
        const before=prior==="idle" || prior==="before" || prior==="pending";
        const send=(name,elapsed)=>styleEvent(a,name,elapsed,t.delay+elapsed);
        if (phase==="idle") styleCancel(a);
        else {
            if (transition && prior==="idle") styleEvent(a,"run",start,0);
            if (before && (phase==="active" || phase==="after")) {
                send("start",start);
                if (phase==="after") send("end",end);
            } else if (prior==="active") {
                if (phase==="before") send("end",start);
                else if (phase==="after") send("end",end);
                else if (!transition && phase==="active" && index!==css.iteration) {
                    const boundary=css.iteration>index ? index+1 : index;
                    send("iteration",(boundary-t.iterationStart)*duration(t));
                }
            } else if (prior==="after" && (phase==="active" || phase==="before")) {
                send("start",end);
                if (phase==="before") styleEvent(a,"end",start,t.delay+end);
            }
        }
        css.phase=phase;
        css.iteration=index;
    }
    // Only send a normalized definition when an effect changes. Do not
    // call author Array.prototype.toJSON with any internal keyframe data.
    const setProto = Object.setPrototypeOf;
    function definition(e,timing) {
        const frames = setProto([],null);
        for (let j=0; j<e.frames.length; ++j) {
            const f = e.frames[j], pairs = setProto([],null);
            for (const key in f.properties) {
                const pair = f.properties[key];
                apply(push,pairs,[setProto([pair[0],pair[1]],null)]);
            }
            if (pairs.length) apply(push,frames,[setProto([f.computedOffset,f.easing,
                f.composite === "auto" ? e.composite : f.composite,pairs],null)]);
        }
        return frames.length ? serial({__proto__:null,frames,accumulate:e.iterationComposite === "accumulate",
            iteration:timing.currentIteration}) : null;
    }
    function sample(a,timing) {
        const e = a.effect;
        const target = a.registered && timing.progress !== null ? a.registered : null;
        const pseudo = target && e.pseudo || "";
        if (a.sampled && (a.sampled !== target || a.pseudo !== pseudo)) {
            host("update:"+a.pseudo,nodeIds.get(a.sampled),a.order,null,0);
            a.sampled = null;
            a.dirty = true;
        }
        if (!target || !e.frames.length && !a.sampled) return;
        const progress = timing.progress, iteration = timing.currentIteration;
        const node = nodeIds.get(target);
        if (!a.dirty) {
            if (!a.sampled || a.progress === progress &&
                (e.iterationComposite !== "accumulate" || a.iteration === iteration)) return;
            a.progress = progress;
            a.iteration = iteration;
            if (host("update:"+pseudo,node,a.order,progress,iteration)) return;
        }
        const source = definition(e,timing);
        if (source !== null) host("set:"+pseudo,node,a.order,source,progress);
        else if (a.sampled) host("update:"+pseudo,node,a.order,null,0);
        a.sampled = source !== null ? target : null;
        a.pseudo = pseudo;
        a.progress = progress;
        a.iteration = iteration;
        a.dirty = false;
    }
    function commit(a) {
        const e = a.effect;
        if (!e || !e.target) return;
        if (e.pseudo || !api.canStyle(e.target))
            throw new DOMException("The target cannot have a style attribute", "NoModificationAllowedError");
        const timing = computed(e,currentTime(a),true);
        const source = definition(e,timing) || '{"frames":[],"accumulate":false}';
        const result = host("commit:",nodeIds.get(e.target),a.order,source,timing.progress);
        if (result === null) throw new DOMException("The target is not rendered", "InvalidStateError");
        api.commitDeclarations(e.target,parse(result));
    }

    // #animation-frame-loop. Active timelines share the rendering lane
    // with requestAnimationFrame. Never keep a frame request alive solely
    // for idle, paused, zero-rate or filling animations.
    const running = new Set(), replacements = new Set(), remap = new Set();
    const size = descriptor(Set.prototype,"size").get, contains = String.prototype.includes;
    let remapEpoch = -1;
    let events = [], ticking = false;
    let pendingFrames = 0, pendingRemoval = false;
    // HTML #update-the-rendering / CSS Animations 2 #event-dispatch.
    // Exposing a CSSAnimation (including through an event listener) moves
    // its clock here. If native paint can sleep, wake for the next iteration
    // or end. Any intervening rendering opportunity still samples the effect.
    function runningDeadline(frame) {
        let next = Infinity;
        apply(each,running,[a=>{
            if (next <= frame) return;
            const css = owned(a);
            if (!css || css.kind !== 1 || css.pseudo || css.custom || a.pending ||
                css.phase !== "active" || a.rate <= 0 || a.start === null ||
                a.timeline !== defaultTimeline(g.document) || a.effect.timing.endDelay ||
                !host("offscreen:",nodeIds.get(css.owner))) {
                next = frame;
                return;
            }
            const t = a.effect.timing;
            const boundary = t.delay + (css.iteration + 1 - t.iterationStart) * duration(t);
            next = min(next, a.start + min(boundary, endTime(t)) / a.rate);
        }]);
        // Match the native CSS clock's one-hour bound on distant wakes.
        return finite(next) ? min(frame + 3600000, max(frame,next)) : frame;
    }
    function schedule(afterTick = false) {
        if (ticking) return;
        const immediate = pendingRemoval || events.length || apply(size,styleChanges,[]);
        if (!pendingFrames && !immediate) {
            api.frames.webDeadline = null;
            return;
        }
        const frame = api.now()+16;
        // Newly queued work must be able to preempt a distant deadline.
        api.frames.webDeadline = afterTick && !immediate ? runningDeadline(frame) :
            min(frame, api.frames.webDeadline ?? Infinity);
    }
    const scheduler = {__proto__:null,
        inFrame() { return ticking || api.frames.invoking; },
        begin(a) { apply(add,running,[a]); ++pendingFrames; schedule(); },
        end(a) { if (apply(remove,running,[a])) --pendingFrames; schedule(); },
        send(event) { apply(push,events,[event]); schedule(); },
        replace(target) {
            apply(add,replacements,[target]);
            pendingRemoval = true;
            schedule();
        }
    };
    function sync(a,state) {
        // CSS Animations / Transitions 2 #animation-composite-order:
        // a disassociated effect joins the global list when restarted.
        if (a.appendOnPlay && state!=="idle") {
            a.order=++agent.next;
            a.appendOnPlay=false;
        }
        const e = a.effect, timing = e && computed(e,currentTime(a));
        const target = e && e.target && relevant(a,timing) ? e.target : null;
        if (target !== a.registered) {
            if (a.registered) removeTarget(a.registered,a);
            if (target) addTarget(target,a);
            a.registered = target;
        }
        if (!drive(a,timing)) sample(a,timing);
        const active = a.timeline && clock(a.timeline) !== null ? timelineOf(a.timeline).scheduler : null;
        // #waiting-for-the-associated-effect. A target whose document
        // has no browsing context cannot present its first frame. Wake
        // pending playback on adoption without polling an inactive tree.
        const waiting = active && a.pending === "play" && e && e.target &&
            !documentFullyActive(nodeDocumentForRegistry(e.target));
        if (waiting && !a.waiting) {
            a.waiting = new WeakRef(a);
            apply(add,agent.inactive,[a.waiting]);
            ++agent.waiting;
        } else if (!waiting && a.waiting) {
            apply(remove,agent.inactive,[a.waiting]);
            a.waiting = null;
            --agent.waiting;
        }
        const owner = !waiting && (a.pending || state === "running" && a.rate !== 0) ? active : null;
        if (a.scheduled !== owner) {
            if (a.scheduled) a.scheduled.end(a);
            if (owner) owner.begin(a);
            a.scheduled = owner;
        }
        if (!a.css && active && target && state === "finished" && timing.progress !== null)
            active.replace(target);
    }
    function adopted() {
        if (agent.adoptionPending) return;
        agent.adoptionPending = true;
        promiseJob(()=>{
            agent.adoptionPending = false;
            apply(each,agent.inactive,[ref=>{
                const a = apply(deref,ref,[]);
                if (!a) {
                    apply(remove,agent.inactive,[ref]);
                    --agent.waiting;
                } else if (a.effect && a.effect.target &&
                    documentFullyActive(nodeDocumentForRegistry(a.effect.target))) {
                    a.dirty = true;
                    a.readyAt = null;
                    sync(a,playState(a));
                }
            }]);
        });
    }
    function queuePlayback(a,type) {
        const timelineTime = clock(a.timeline);
        const event = createTrustedEvent(AnimationPlaybackEvent,type,{__proto__:null,
            currentTime:type === "cancel" ? null : currentTime(a), timelineTime});
        const send = () => dispatch(a.object,event,false);
        if (!a.timeline) {
            api.queueTask(send);
            return;
        }
        const timeline = timelineOf(a.timeline);
        let when = timelineTime;
        if (type === "finish" && when !== null)
            when = a.start === null || !a.rate || effectEnd(a) === Infinity ? null :
                a.start + effectEnd(a)/a.rate;
        timeline.scheduler.send({__proto__:null,when:when === null ? -Infinity : when+timeline.origin,
            a:eventOwner(a),playback:true,send});
    }
    // #removing-replaced-animations. Walk the stack top down, collecting
    // the union of properties covered by higher replaceable effects.
    function replaceTarget(target) {
        const bucket = internalsOf(target).targetAnimations;
        if (!bucket || !__dom_contains(nodeIds.get(g.document),nodeIds.get(target))) return;
        const entries = [];
        apply(each,bucket.entries,[a=>{
            if (!a.css && a.timeline && playState(a) === "finished" && computed(a.effect,currentTime(a)).progress !== null)
                apply(push,entries,[a]);
        }]);
        apply(sort,entries,[order]);
        let logical = false, remaining = 0;
        const seen = {__proto__:null};
        for (let i=entries.length-1; i>=0; --i) {
            const a = entries[i], e = a.effect;
            const covered = seen[e.pseudo] ||= {__proto__:null};
            let replaced = true;
            for (let j=0; j<e.frames.length; ++j) {
                const props = e.frames[j].properties;
                for (const name in props) {
                    const css = props[name][0];
                    if (apply(contains,css,["inline"]) || apply(contains,css,["block"])) logical = true;
                    const longhands = parse(host("names:"+(e.pseudo || ""),nodeIds.get(target),css));
                    for (let k=0; k<longhands.length; ++k) {
                        if (!covered[longhands[k]]) replaced = false;
                        covered[longhands[k]] = true;
                    }
                }
            }
            if (replaced && a.replace === "active") {
                a.replace = "removed";
                sync(a,"finished");
                queuePlayback(a,"remove");
            } else ++remaining;
        }
        // Re-evaluate physical coverage if a writing mode changes.
        // No frame request is needed for a stack of held values.
        if (logical && remaining > 1) {
            apply(add,remap,[bucket.ref]);
            api.frames.webLogical = true;
        }
    }
    function tick() {
        if (ticking) return;
        flushChanges();
        if (api.frames.webLogical) {
            const epoch = __dom_epoch();
            if (epoch !== remapEpoch) {
                remapEpoch = epoch;
                apply(each,remap,[ref=>{
                    apply(remove,remap,[ref]);
                    const target = apply(deref,ref,[]);
                    if (target) scheduler.replace(target);
                }]);
                api.frames.webLogical = apply(size,remap,[]) !== 0;
            }
        }
        if (api.frames.webDeadline === null) return;
        ticking = true;
        api.frames.webDeadline = null;
        try {
            const work = [];
            apply(each,running,[a=>apply(push,work,[a])]);
            for (let i=0; i<work.length; ++i) advance(work[i]);
            // Advance all controls at the same timeline sample first. The
            // last display/overlay frame may retire sibling transitions.
            if (boxBoundary) flushChanges();
            apply(each,styleChanges,[styleFrame]);
            if (pendingRemoval) {
                pendingRemoval = false;
                apply(each,replacements,[target=>{
                    apply(remove,replacements,[target]);
                    replaceTarget(target);
                }]);
            }
            __callback_checkpoint();
            const queue = events;
            events = [];
            apply(sort,queue,[eventOrder]);
            for (let i=0; i<queue.length; ++i) {
                queue[i].send();
                // HTML #clean-up-after-running-script. Jobs from a playback
                // event callback must run before the next rendering step.
                __callback_checkpoint();
            }
        } finally {
            ticking = false;
            schedule(true);
        }
    }
    trust.webAnimations = {__proto__:null,animate:animateTarget,timeline:defaultTimeline,tick,adopted,agent,refresh,nativeEvents,queueNative,needsStyleUpdate,flushChanges,observeEvents};
}
