// Media Capture and Streams (w3c/mediacapture-main a5a230dd9) and
// Media Capture from DOM Elements (c69833453). Producers here are
// page-owned media and canvases. No device access is involved.
function installMediaStreams(g, api) {
    "use strict";
    const {EventTarget, Event, DOMException, WeakRef, Set, Symbol, TypeError, Promise} = g;
    const {createTrustedEvent, dispatch, domString, nodeIds, uuid, queue, now} = api;
    const apply = Reflect.apply, define = Object.defineProperty, descriptor = Object.getOwnPropertyDescriptor;
    const keys = Object.keys, create = Object.create, names = Object.getOwnPropertyNames;
    const push = Array.prototype.push, splice = Array.prototype.splice, includes = Array.prototype.includes;
    const setAdd = Set.prototype.add, setDelete = Set.prototype.delete, setEach = Set.prototype.forEach;
    const deref = WeakRef.prototype.deref, finite = Number.isFinite, max = Math.max, min = Math.min;
    const agent = api.shared.streams ||= {__proto__:null,streams:api.slots(),tracks:api.slots(),
        events:api.slots(),errors:api.slots(),roots:new Set()};
    const streams = agent.streams, tracks = agent.tracks;
    const token = create(null);
    function invalid() { throw new TypeError("Invalid MediaStream argument or receiver"); }
    function isObject(value) { return value !== null && (typeof value === "object" || typeof value === "function"); }
    function stream(value) { return streams.get(value) || invalid(); }
    function track(value) { return tracks.get(value) || invalid(); }
    function expose(C) {
        const proto = C.prototype;
        define(proto,Symbol.toStringTag,{__proto__:null,value:C.name,configurable:true});
        const own = names(proto);
        for (let i=0; i<own.length; ++i) if (own[i] !== "constructor")
            define(proto,own[i],{__proto__:null,enumerable:true});
        define(g,C.name,{__proto__:null,value:C,configurable:true,writable:true});
    }
    function handler(proto,name,brand) {
        define(proto,"on"+name,{__proto__:null,enumerable:true,configurable:true,
            get() { brand(this); return api.getHandler(this,name); },
            set(value) { brand(this); api.setHandler(this,name,isObject(value) ? value : null); }});
    }
    // Only the track set owns its members. Back edges to streams, clones
    // and consumers are weak. A discarded stream cannot keep an element
    // playing, nor can a retained producer keep all past consumers alive.
    function visit(bag, fn) {
        apply(setEach,bag,[ref=>{
            const item=apply(deref,ref,[]);
            if (item) fn(item,ref);
            else apply(setDelete,bag,[ref]);
        }]);
    }
    function watch(bag,item) {
        const ref=new WeakRef(item);
        apply(setAdd,bag,[ref]);
        return ref;
    }
    function indexOf(s,t) {
        for (let i=0; i<s.members.length; ++i) if (s.members[i].object===t) return i;
        return -1;
    }
    function notify(s) {
        visit(s.consumers,consumer=>consumer.changed());
    }
    function changed(t) {
        if (t.kind==="audio") gateAudio(t);
        visit(t.owners,notify);
    }
    function membership(s,object,add,signal) {
        const t=track(object), index=indexOf(s,object);
        if ((index<0)!==add) return;
        if (add) {
            apply(push,s.members,[{__proto__:null,object,t,ref:watch(t.owners,s)}]);
        } else {
            apply(setDelete,t.owners,[s.members[index].ref]);
            apply(splice,s.members,[index,1]);
        }
        if (!signal) return;
        notify(s);
        const emit=()=>dispatch(s.object,createTrustedEvent(MediaStreamTrackEvent,add?"addtrack":"removetrack",
            {__proto__:null,track:object}),false);
        // A media element changes the set of selected tracks together.
        // Deliver its notifications in order after committing the set.
        if (signal==="capture") queue(emit);
        else emit();
    }
    function snapshot(s,kind) {
        const out=[];
        for (let i=0; i<s.members.length; ++i) {
            const m=s.members[i];
            if (!kind || m.t.kind===kind) apply(push,out,[m.object]);
        }
        return out;
    }
    function live(s,audioOnly=false) {
        for (let i=0; i<s.members.length; ++i) {
            const t=s.members[i].t;
            if (!t.ended && (!audioOnly || t.kind==="audio")) return true;
        }
        return false;
    }
    class MediaStream extends EventTarget {
        constructor(value=undefined) {
            super();
            const s={__proto__:null,object:this,id:uuid(),members:[],consumers:new Set()};
            streams.set(this,s);
            if (!arguments.length) return;
            const other=streams.get(value);
            if (other) {
                for (let i=0; i<other.members.length; ++i) membership(s,other.members[i].object,true,false);
            } else {
                if (!isObject(value)) invalid();
                for (const object of value) membership(s,object,true,false);
            }
        }
        get id() { return stream(this).id; }
        get active() { return live(stream(this)); }
        getTracks() { return snapshot(stream(this)); }
        getAudioTracks() { return snapshot(stream(this),"audio"); }
        getVideoTracks() { return snapshot(stream(this),"video"); }
        getTrackById(id) {
            const s=stream(this);
            if (!arguments.length) invalid();
            id=domString(id);
            for (let i=0; i<s.members.length; ++i)
                if (s.members[i].t.id===id) return s.members[i].object;
            return null;
        }
        addTrack(object) { membership(stream(this),object,true,true); }
        removeTrack(object) { membership(stream(this),object,false,true); }
        clone() {
            const s=stream(this), copy=new MediaStream(), out=stream(copy);
            for (let i=0; i<s.members.length; ++i)
                membership(out,cloneTrack(s.members[i].t),true,false);
            return copy;
        }
    }
    handler(MediaStream.prototype,"addtrack",stream);
    handler(MediaStream.prototype,"removetrack",stream);
    class MediaStreamTrackEvent extends Event {
        constructor(type, init) {
            if (arguments.length<2) invalid();
            super(type,init);
            if (!isObject(init)) invalid();
            const value=init.track;
            track(value);
            agent.events.set(this,value);
        }
        get track() { return agent.events.get(this) || invalid(); }
    }
    class OverconstrainedError extends DOMException {
        constructor(constraint,message="") {
            if (!arguments.length) invalid();
            const name=domString(constraint);
            super(domString(message),"OverconstrainedError");
            agent.errors.set(this,{__proto__:null,name});
        }
        get constraint() { return (agent.errors.get(this)||invalid()).name; }
    }
    // #garbage-collection. A live track with a mute/unmute/ended listener
    // has an observable lifetime even if it has no current consumers.
    function listeners(object) {
        const p=streams.get(object)?.producer;
        if (p) {
            const root=p.state.captureListeners ||= new Set();
            apply(api.hasStreamListener(object) ? setAdd : setDelete,root,[object]);
            return;
        }
        const t=tracks.get(object);
        if (!t) return;
        const active=!t.ended && api.hasTrackListener(object);
        apply(active ? setAdd : setDelete,agent.roots,[object]);
    }
    function source(kind,label,muted) {
        return {__proto__:null,kind,label,muted,tracks:new Set(),ended:false};
    }
    function setMuted(t,value) {
        if (t.ended || t.muted===value) return;
        t.muted=value;
        changed(t);
        dispatch(t.object,createTrustedEvent(Event,value?"mute":"unmute"),false);
    }
    function stop(t,fire) {
        if (t.ended) return;
        t.ended=true;
        apply(setDelete,agent.roots,[t.object]);
        apply(setDelete,t.source.tracks,[t.ref]);
        if (t.source.stopped) t.source.stopped(t);
        changed(t);
        if (fire) dispatch(t.object,createTrustedEvent(Event,"ended"),false);
    }
    function endSource(src) {
        if (src.ended) return;
        src.ended=true;
        visit(src.tracks,t=>stop(t,true));
    }
    function createTrack(src,original) {
        const object=src.canvas ? new CanvasCaptureMediaStreamTrack(token) : new MediaStreamTrack(token);
        const t={__proto__:null,object,id:uuid(),kind:src.kind,label:src.label,source:src,owners:new Set(),
            enabled:true,ended:src.ended || !!original?.ended,muted:src.muted,
            constraints:original ? original.constraints : create(null)};
        tracks.set(object,t);
        if (!t.ended) {
            t.ref=watch(src.tracks,t);
            if (src.started) src.started(t,original);
        }
        return object;
    }
    function cloneTrack(t) { return createTrack(t.source,t); }
    class MediaStreamTrack extends EventTarget {
        constructor(key=undefined) {
            if (key!==token) invalid();
            super();
        }
        get kind() { return track(this).kind; }
        get id() { return track(this).id; }
        get label() { return track(this).label; }
        get muted() { return track(this).muted; }
        get enabled() { return track(this).enabled; }
        set enabled(value) {
            const t=track(this);
            if (t.enabled===!!value) return;
            t.enabled=!!value;
            if (!t.ended) changed(t);
        }
        get readyState() { return track(this).ended ? "ended" : "live"; }
        clone() { return cloneTrack(track(this)); }
        stop() { stop(track(this),false); }
        getCapabilities() { return capabilities(track(this)); }
        getSettings() { return settings(track(this)); }
        getConstraints() { return copyDictionary(track(this).constraints); }
        async applyConstraints(value=undefined) {
            const t=track(this), constraints=convertConstraints(value,true);
            if (!t.ended) t.constraints=constraints;
        }
    }
    handler(MediaStreamTrack.prototype,"ended",track);
    handler(MediaStreamTrack.prototype,"mute",track);
    handler(MediaStreamTrack.prototype,"unmute",track);
    class CanvasCaptureMediaStreamTrack extends MediaStreamTrack {
        get canvas() { return track(this).source.canvas || invalid(); }
        requestFrame() {
            const t=track(this);
            if (!t.source.canvas) invalid();
            if (!t.ended) t.requested=true;
        }
    }
    expose(MediaStream);
    expose(MediaStreamTrack);
    expose(MediaStreamTrackEvent);
    expose(CanvasCaptureMediaStreamTrack);
    expose(OverconstrainedError);

    // MediaTrackConstraints and Web IDL dictionary conversion. Unrecognized
    // constraints are ignored. The properties in the getUserMedia constraint
    // table do not reconfigure a DOM producer (#media-track-constraints).
    const isArray=Array.isArray, iterator=Symbol.iterator;
    const fields = ["aspectRatio","autoGainControl","backgroundBlur","channelCount","deviceId",
        "echoCancellation","facingMode","frameRate","groupId","height","latency",
        "noiseSuppression","resizeMode","sampleRate","sampleSize","width"];
    function copyDictionary(value) {
        if (!isObject(value)) return value;
        const clone=isArray(value)?[]:{}, list=keys(value);
        for (let i=0; i<list.length; ++i) {
            const k=list[i];
            define(clone,k,{__proto__:null,value:copyDictionary(value[k]),writable:true,enumerable:true,configurable:true});
        }
        return clone;
    }
    function asSequence(value,convert) {
        if (!isObject(value)) invalid();
        const out=[];
        for (const v of value) apply(push,out,[convert(v)]);
        return out;
    }
    function constraint(key,value) {
        const string=key==="deviceId" || key==="groupId" || key==="facingMode" || key==="resizeMode";
        const bool=key==="autoGainControl" || key==="backgroundBlur" || key==="noiseSuppression";
        const numeric=!string && !bool && key!=="echoCancellation";
        const floating=key==="aspectRatio" || key==="frameRate" || key==="latency";
        function scalar(x) {
            if (bool) return !!x;
            if (numeric) {
                const n=+x;
                if (floating && !finite(n)) invalid();
                return floating ? n : n>>>0;
            }
            if (key==="echoCancellation" && typeof x==="boolean") return x;
            if (string && isObject(x)) return asSequence(x,domString);
            return domString(x);
        }
        if (!isObject(value)) return scalar(value);
        if (string) {
            const method=value[iterator];
            if (method!=null) {
                const input={__proto__:null,[iterator]() { return apply(method,value,[]); }};
                return asSequence(input,domString);
            }
        }
        const out=create(null);
        const props=numeric ? ["max","min","exact","ideal"] : ["exact","ideal"];
        for (let i=0; i<props.length; ++i) {
            const k=props[i], v=value[k];
            if (v!==undefined) out[k]=scalar(v);
        }
        return out;
    }
    function convertConstraints(value,advanced) {
        const out=create(null);
        if (value==null) return out;
        if (!isObject(value)) invalid();
        for (let i=0; i<fields.length; ++i) {
            const k=fields[i], v=value[k];
            if (v!==undefined) out[k]=constraint(k,v);
        }
        if (advanced) {
            const list=value.advanced;
            if (list!==undefined) out.advanced=asSequence(list,v=>convertConstraints(v,false));
        }
        return out;
    }
    function settings(t) {
        // DOM producers have no deviceId, facingMode or groupId to
        // retain once ended (#inherent-constrainable-track-properties).
        if (t.ended) return {};
        const src=t.source;
        if (src.canvas) {
            const size=__canvas_2d(nodeIds.get(src.canvas),"size",[]);
            const result={width:size[0],height:size[1]};
            if (size[1]) result.aspectRatio=size[0]/size[1];
            if (src.rate!==undefined) result.frameRate=src.rate;
            return result;
        }
        if (src.settings) return src.settings();
        return {};
    }
    function capabilities(t) {
        const actual=settings(t), out={}, list=keys(actual);
        for (let i=0; i<list.length; ++i) {
            const name=list[i], value=actual[name];
            if (typeof value==="number") out[name]={min:value,max:value};
        }
        return out;
    }

    // Capture on paint, not readback. An explicit rate re-arms a track
    // periodically. Evaluate elapsed periods at the next actual paint,
    // so an idle or zero-rate canvas has no repeating timer.
    const mapSize=descriptor(Map.prototype,"size").get;
    const canvases = new Map(), dirty = new Set(), sources = new Set();
    const mapGet = Map.prototype.get, mapSet = Map.prototype.set, mapDelete = Map.prototype.delete;
    const sizeOf = descriptor(Set.prototype,"size").get;
    const floor = Math.floor, control = __media_control;
    const empty = bag => apply(sizeOf,bag,[])===0;
    function canvasChanged(id) {
        const bag=apply(mapGet,canvases,[id]);
        if (!bag) return;
        apply(setAdd,dirty,[id]);
        if (api.frames.captureDeadline===null) api.frames.captureDeadline=now()+16;
    }
    function sample(t,requested) {
        const src=t.source;
        const result=control(src.node,t.capture,"captureSample",requested);
        if (result===-1) return false;
        if (result && result.length===2) {
            t.width=result[0];
            t.height=result[1];
            t.version=(t.version || 0)+1;
            t.requested=false;
            changed(t);
        }
        return true;
    }
    function paint() {
        api.frames.captureDeadline=null;
        const stamp=now();
        apply(setEach,dirty,[id=>{
            apply(setDelete,dirty,[id]);
            const bag=apply(mapGet,canvases,[id]);
            if (!bag) return;
            visit(bag,t=>{
                if (t.ended) return;
                const src=t.source;
                if (src.rate===undefined) t.requested=true;
                else if (src.rate>0 && stamp>=t.next) {
                    t.requested=true;
                    const period=1000/src.rate;
                    t.next+=period*(1+floor((stamp-t.next)/period));
                }
                const muted=!sample(t,t.requested);
                if (t.muted!==muted) queue(()=>setMuted(t,muted));
            });
            if (empty(bag)) apply(mapDelete,canvases,[id]);
        }]);
    }
    function startVideo(t) {
        t.capture=control(t.source.node,0,"captureOpen",t);
    }
    function stopVideo(t) {
        control(t.source.node,t.capture,"captureStop");
    }
    function captureCanvas(canvas,rate) {
        api.requireCanvas(canvas);
        if (rate!==undefined) {
            rate=+rate;
            if (!finite(rate)) invalid();
        }
        const node=nodeIds.get(canvas);
        if (!__canvas_2d(node,"clean",[]))
            throw new DOMException("Canvas is not origin-clean","SecurityError");
        if (rate<0) throw new DOMException("Negative frame request rate","NotSupportedError");
        const src=source("video","",false);
        src.canvas=canvas;
        src.node=node;
        src.rate=rate;
        src.started=function(t) {
            let bag=apply(mapGet,canvases,[node]);
            if (!bag) {
                bag=new Set();
                apply(mapSet,canvases,[node,bag]);
            }
            t.paintRef=watch(bag,t);
            t.requested=true;
            t.next=rate>0 ? now()+1000/rate : Infinity;
            startVideo(t);
        };
        src.stopped=function(t) {
            const bag=apply(mapGet,canvases,[node]);
            if (bag) {
                apply(setDelete,bag,[t.paintRef]);
                if (empty(bag)) apply(mapDelete,canvases,[node]);
            }
            stopVideo(t);
        };
        watch(sources,src);
        const out=new MediaStream();
        membership(stream(out),createTrack(src),true,false);
        return out;
    }
    function method(proto,operation) {
        define(proto,operation.name,{__proto__:null,value:operation,enumerable:true,writable:true,configurable:true});
    }
    method(g.HTMLCanvasElement.prototype,{captureStream(frameRequestRate=undefined) {
        return captureCanvas(this,frameRequestRate);
    }}.captureStream);

    // Media Capture from DOM Elements §HTML Media Element Media Capture
    // Extensions. A track belongs to a selection, not just to a URL.
    // Muting the element or changing its volume affects only local output.
    function enabled(entry) {
        return entry.kind==="audio" ? entry.record.enabled : entry.record.selected;
    }
    function updateSource(src) {
        const state=src.state;
        if (src.ended) return;
        let muted=state.paused || state.ended || state.seeking || state.error!==null ||
            state.readyState<2 || (src.kind==="audio" && state.rateMuted) ||
            (src.entry.streamTrack ? !src.entry.streamTrack.enabled || src.entry.streamTrack.muted ||
                src.entry.streamTrack.ended : !control(src.node,state.player,"captureClean"));
        if (!muted && src.kind==="video") {
            visit(src.tracks,t=>{
                if (!sample(t,true) || !t.version) muted=true;
            });
        }
        if (src.muted===muted) return;
        src.muted=muted;
        visit(src.tracks,t=>setMuted(t,muted));
    }
    function makeSelection(producer,entry,initial) {
        const {state,element}=producer, src=source(entry.kind,entry.record.label,true);
        src.element=element;
        src.node=nodeIds.get(element);
        src.state=state;
        src.producer=producer;
        src.entry=entry;
        if (entry.kind==="video") {
            src.settings=()=>({width:state.videoWidth,height:state.videoHeight});
            src.started=function(t) {
                startVideo(t);
                if (!src.muted) sample(t,true);
            };
            src.stopped=stopVideo;
        } else {
            src.started=startAudio;
            src.settings=()=>audioSettings(src);
        }
        watch(sources,src);
        const object=createTrack(src);
        apply(push,producer.entries,[{__proto__:null,entry,src,object}]);
        updateSource(src);
        membership(producer.out,object,true,initial?false:"capture");
    }
    function discardSelection(producer,slot) {
        // Ended listeners and their promise reactions get a turn before
        // removetrack, including when load() cancels the media task source.
        queue(()=>{
            endSource(slot.src);
            queue(()=>membership(producer.out,slot.object,false,"capture"));
        });
    }
    function reconcile(producer,initial) {
        const {element,state,entries}=producer;
        const video=api.video(element);
        const selected=[];
        if (state.readyState>0 && !state.ended) {
            for (let i=0; i<state.mediaTracks.length; ++i) {
                const entry=state.mediaTracks[i];
                if (enabled(entry) && (video || entry.kind==="audio")) apply(push,selected,[entry]);
            }
        }
        for (let i=entries.length-1; i>=0; --i) {
            const slot=entries[i];
            if (apply(includes,selected,[slot.entry])) continue;
            apply(splice,entries,[i,1]);
            discardSelection(producer,slot);
        }
        for (let i=0; i<selected.length; ++i) {
            const entry=selected[i];
            let found;
            for (let j=0; j<entries.length; ++j) if (entries[j].entry===entry) {found=entries[j];break;}
            if (found) updateSource(found.src);
            else makeSelection(producer,entry,initial);
        }
    }
    function reconcileAll(state) {
        const bag=state.capturers;
        if (!bag) return;
        visit(bag,p=>reconcile(p,false));
        if (state.player>=0)
            control(nodeIds.get(state.element),state.player,"captureObserve",!empty(bag) && api.video(state.element));
        if (empty(bag)) state.capturers=null;
    }
    function update(state) {
        if (!state.capturers || state.captureTask) return;
        state.captureTask=true;
        queue(()=>{
            state.captureTask=false;
            reconcileAll(state);
        });
    }
    function retire(state) {
        if (!state.capturers) return;
        visit(state.capturers,p=>{
            while (p.entries.length) {
                const slot=p.entries[p.entries.length-1];
                p.entries.length--;
                discardSelection(p,slot);
            }
        });
    }
    method(g.HTMLMediaElement.prototype,{captureStream() {
        const state=api.mediaRecord(this);
        const object=new MediaStream(), out=stream(object);
        const producer={__proto__:null,element:this,state,out,entries:[]};
        out.producer=producer;
        watch(state.capturers ||= new Set(),producer);
        reconcile(producer,true);
        if (state.player>=0 && api.video(this)) control(nodeIds.get(this),state.player,"captureObserve",true);
        return object;
    }}.captureStream);

    // Web Audio §§MediaStreamAudioSourceNode, MediaStreamTrackAudioSourceNode,
    // MediaStreamAudioDestinationNode. A clone has its own mute/enable gate
    // and shares the producer, never another consumer's read position.
    function startAudio(t,original) {
        const src=t.source, shared=original || src.entry?.streamTrack;
        t.audio=control(src.node,shared ? shared.audio : src.state?.player || 0,
            "captureAudioOpen",t,shared?1:src.owner?2:0);
        gateAudio(t);
    }
    function gateAudio(t) {
        if (t.audio) control(t.source.node,t.audio,"captureAudioState",
            t.enabled && !t.muted && !t.ended,t.ended);
    }
    function audioSettings(src) {
        let settings;
        visit(src.tracks,t=>{
            if (!settings) {
                const f=control(src.node,t.audio,"captureAudioSettings");
                if (f) settings={sampleRate:f[0],channelCount:f[1]};
            }
        });
        return settings || {};
    }
    function destination() {
        const src=source("audio","",false);
        src.owner=true;
        src.started=startAudio;
        src.settings=()=>src.details ? src.details() : audioSettings(src);
        watch(sources,src);
        const object=new MediaStream(), t=createTrack(src);
        membership(stream(object),t,true,false);
        return {__proto__:null,object,src,id:track(t).audio};
    }
    function audioInput(object,single) {
        let chosen;
        if (single) {
            const t=track(object);
            if (t.kind==="audio") chosen=t;
        } else {
            const s=stream(object);
            // Generated identifiers are ASCII. Compare by code unit and
            // pin that track for the node's entire lifetime.
            for (let i=0; i<s.members.length; ++i) {
                const t=s.members[i].t;
                if (t.kind==="audio" && (!chosen || t.id<chosen.id)) chosen=t;
            }
        }
        if (!chosen) throw new DOMException("No audio track","InvalidStateError");
        return chosen;
    }
    function output(c,playing) {
        const {element,state}=c;
        let ids="";
        if (playing) {
            const entries=state.mediaTracks;
            for (let i=0; i<entries.length; ++i) {
                const e=entries[i], t=e.streamTrack;
                if (e.kind==="audio" && e.record.enabled && !t.ended && t.audio) {
                    if (ids) ids+=",";
                    ids+=t.audio;
                }
            }
        }
        const gain=api.volume(element,state);
        if (c.audioIds===ids && c.gain===gain) return;
        c.audioIds=ids;
        c.gain=gain;
        control(nodeIds.get(element),0,"captureOutput",ids,gain);
    }

    // Media Capture and Streams §MediaStreams in Media Elements.
    // No buffering or seeking. Keep the latest live sample and a linear
    // timeline that advances only during playout. The 250 ms timeupdate
    // task is independent of frame delivery and is disarmed on pause.
    const later=g.setTimeout, cancelLater=g.clearTimeout;
    function position(c) {
        const state=c.state;
        if (c.start!==null) state.position=max(state.position,(now()-c.start)/1000);
        return state.position;
    }
    function sync(c) {
        const {element,state}=c;
        const playing=!state.paused && !state.ended && !state.error && state.readyState>=3 && api.active(element);
        output(c,playing);
        if (!playing) {
            position(c);
            c.start=null;
            if (c.timer!==null) apply(cancelLater,g,[c.timer]);
            c.timer=null;
        } else {
            if (c.start===null) c.start=now()-state.position*1000;
            if (c.timer===null) {
                c.timer=apply(later,g,[()=>{
                    c.timer=null;
                    if (state.stream!==c || c.start===null) return;
                    position(c);
                    api.tick(element,state);
                    sync(c);
                },250]);
            }
            show(c);
        }
    }
    function show(c) {
        const {element,state}=c;
        if (!api.video(element)) return;
        let selected;
        for (let i=0; i<state.mediaTracks.length; ++i) {
            const entry=state.mediaTracks[i];
            if (entry.kind==="video" && entry.record.selected) {
                selected=entry.streamTrack;
                break;
            }
        }
        if (!selected || !selected.version) return;
        const disabled=!selected.enabled;
        const key=selected.id+"|"+selected.version+"|"+disabled+"|"+state.showPoster;
        if (key===c.shown) return;
        c.shown=key;
        control(nodeIds.get(element),selected.capture,"captureShow",disabled,state.showPoster);
        if (state.videoWidth!==selected.width || state.videoHeight!==selected.height) {
            state.videoWidth=selected.width;
            state.videoHeight=selected.height;
            api.fire(element,state,"resize");
        }
        c.count++;
        update(state);
    }
    function updateTracks(c) {
        const {s,element,state}=c, list=state.mediaTracks;
        for (let i=list.length-1; i>=0; --i) {
            const entry=list[i];
            if (indexOf(s,entry.streamTrack.object)>=0) continue;
            apply(splice,list,[i,1]);
            api.removed(element,state,entry);
        }
        let selected=false;
        for (let i=0; i<list.length; ++i)
            if (list[i].record.selected) selected=true;
        for (let i=0; i<s.members.length; ++i) {
            const t=s.members[i].t;
            if (t.kind==="video" && !api.video(element)) continue;
            let present=false;
            for (let j=0; j<list.length; ++j) if (list[j].streamTrack===t) {present=true;break;}
            if (present) continue;
            api.addTracks(element,state,[{__proto__:null,kind:t.kind,id:t.id,label:t.label,language:"",
                active:t.kind==="audio" || !selected}]);
            list[list.length-1].streamTrack=t;
            if (t.kind==="video") selected=true;
        }
    }
    function refresh(c) {
        const {s,element,state}=c;
        if (state.stream!==c) return;
        const active=live(s,!api.video(element));
        let hasFrame=false, needFrame=false, hasAudio=false;
        updateTracks(c);
        for (let i=0;i<state.mediaTracks.length;++i) {
            const entry=state.mediaTracks[i],t=entry.streamTrack;
            if (t.ended) continue;
            if (entry.kind==="audio") hasAudio=true;
            if (entry.record.selected) {
                needFrame=true;
                hasFrame=!!t.version;
            }
        }
        if (!active) {
            if (c.active && state.readyState>=1 && !state.ended) {
                c.active=false;
                state.duration=position(c);
                c.start=null;
                state.timeCache=null;
                api.fire(element,state,"durationchange");
                api.end(element,state);
                sync(c);
            }
            return;
        }
        c.active=true;
        if (needFrame ? !hasFrame : !hasAudio) return;
        if (state.ended) {
            if (!c.restart && !api.autoplay(element)) return;
            state.ended=false;
            state.canAutoplay=true;
        }
        c.restart=false;
        if (state.duration!==Infinity) {
            state.duration=Infinity;
            api.fire(element,state,"durationchange");
        }
        if (state.readyState<2 || !state.paused || !c.shown) show(c);
        if (state.readyState===0) api.ready(element,state,1);
        api.ready(element,state,4);
        sync(c);
    }
    function attach(element,state,object) {
        const s=stream(object);
        const c={__proto__:null,s,element,state,start:null,timer:null,active:false,queued:false,
            count:0,shown:null,restart:false,changed() {
                if (state.stream!==c || c.queued) return;
                c.queued=true;
                api.mediaTask(element,state,()=>{
                    c.queued=false;
                    refresh(c);
                });
            }};
        c.ref=watch(s.consumers,c);
        state.stream=c;
        state.defaultStart=0;
        state.seekable=false;
        api.local(element,state);
        c.changed();
    }
    function detach(state) {
        const c=state.stream;
        if (!c) return;
        state.stream=null;
        if (c.timer!==null) apply(cancelLater,g,[c.timer]);
        apply(setDelete,c.s.consumers,[c.ref]);
        control(nodeIds.get(c.element),0,"captureClose");
    }
    function retired() {
        visit(sources,src=>{
            src.ended=true;
            visit(src.tracks,t=>stop(t,false));
        });
    }
    function assigned(state) {return !!streams.get(state.provider);}
    const media=g.HTMLMediaElement.prototype, preload=descriptor(media,"preload");
    if (preload) define(media,"preload",{__proto__:null,configurable:true,enumerable:true,
        get() { return assigned(api.mediaRecord(this))?"none":apply(preload.get,this,[]); },
        set(value) {
            if (assigned(api.mediaRecord(this))) domString(value);
            else apply(preload.set,this,[value]);
        }});
    return {__proto__:null,assigned,isStream:object=>!!streams.get(object),attach,detach,
        position,sync,update,retire,paint,canvasChanged,listeners,retired,show,audioInput,destination,
        get hasCanvas() { return apply(mapSize,canvases,[])!==0; }};
}
