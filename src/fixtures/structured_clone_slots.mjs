// HTML #structuredserializeinternal and #structureddeserialize. Boxed
// primitive values are leaves, even with enumerable expandos or no prototype.
const values = [false, true, -0, NaN, Infinity, -Infinity, -2.5, 1n << 90n,
                -123456789012345678901234567890n, "", "\ud800\u0000\udfff😀"];
const boxes = values.map(x => {
    const box = Object.setPrototypeOf(Object(x), null);
    for (const key of ["valueOf", "toString", "constructor", Symbol.toStringTag])
        Object.defineProperty(box, key, {enumerable:true, get() { throw Error("author hook"); }});
    return box;
});
const graph = {boxes, again:boxes[0], map:new Map([[boxes[0],boxes[1]]])};
graph.self = graph;
function verify(c, label) {
    check(c.self === c && c.again === c.boxes[0] && c.map.get(c.again) === c.boxes[1], label+" aliases");
    for (let i = 0; i < values.length; i++) {
        const copy = c.boxes[i], proto = Object.getPrototypeOf(Object(values[i]));
        check(copy !== boxes[i] && Object.getPrototypeOf(copy) === proto &&
            Object.is(proto.valueOf.call(copy),values[i]) && !Object.hasOwn(copy, "valueOf"), label+" "+i);
    }
}
verify(structuredClone(graph), "direct");
const channel = new MessageChannel();
const delivery = new Promise(resolve => {channel.port1.onmessage = e => resolve(e.data);});
channel.port2.postMessage(graph);
verify(await delivery, "port");
channel.port1.close();
channel.port2.close();

const poison = () => {throw new Error("unexpected trap");};
const proxy = new Proxy(new Number(12), {ownKeys:poison, get:poison, getPrototypeOf:poison});
const revoked = Proxy.revocable([], {});
revoked.revoke();
for (const bad of [proxy, revoked.proxy, Symbol(), Object(Symbol()), Promise.resolve(),
                   new WeakMap(), new Response(), new Headers(), new FormData(), new Event("x"),
                   new EventTarget(), channel, globalThis])
    throws(() => structuredClone(bad), "DataCloneError", "nonserializable");
const fake = Object.create(Number.prototype);
fake.own = 42;
const plain = structuredClone(fake);
check(Object.getPrototypeOf(plain) === Object.prototype && plain.own === 42, "ordinary object");
throws(() => structuredClone(), "TypeError", "arity");
throws(() => structuredClone(1, false), "TypeError", "dictionary");
throws(() => structuredClone.call({}, 1, {get transfer(){throw new Error("order");}}), "TypeError", "receiver");
check(structuredClone(undefined, null) === undefined, "empty dictionary");

const error = new RangeError("old");
const stack = error.stack;
error.cause = error;
const copy = structuredClone(error);
check(copy instanceof RangeError && copy.stack === stack && !Object.hasOwn(copy, "stack"), "stack slot");
const cause = Object.getOwnPropertyDescriptor(copy, "cause");
check(cause.value === copy && !cause.enumerable && cause.writable && cause.configurable, "cause cycle");
let reads = 0;
Object.defineProperty(error, "name", {get(){reads++; return {toString:poison};}});
for (const key of ["message", "stack", "cause"]) Object.defineProperty(error, key, {get:poison, configurable:true});
const fallback = structuredClone(error);
check(reads === 1 && fallback.name === "Error" && !Object.hasOwn(fallback, "message") &&
    !Object.hasOwn(fallback, "cause"), "error accessors");
Object.defineProperty(error, "message", {value:0});
check(structuredClone(error).message === "0", "ToString");
Object.defineProperty(error, "message", {value:Symbol()});
throws(() => structuredClone(error), "TypeError", "symbol message");
const exception = new DOMException("internal", "NotFoundError");
for (const key of ["message", "stack", "name"]) Object.defineProperty(exception, key, {get:poison});
const ex = structuredClone(exception);
check(ex instanceof DOMException && ex.message === "internal" && ex.name === "NotFoundError", "DOMException");

const buf = new ArrayBuffer(8, {maxByteLength:16});
const views = [new Uint16Array(buf, 4), new Uint16Array(buf, 4, 2), new DataView(buf, 4), new DataView(buf, 4, 4)];
buf.resize(2);
for (const view of views) throws(() => structuredClone(view), "DataCloneError", "out of bounds");
buf.resize(8);
const [auto, fixed, dv, dvFixed] = structuredClone(views, {transfer:[buf]});
auto.buffer.resize(16);
check(auto.length === 6 && fixed.length === 2 && dv.byteLength === 12 && dvFixed.byteLength === 4 &&
    auto.buffer === dv.buffer && buf.byteLength === 0, "auto/fixed views");

const original = new Uint8Array([1, 2, 3]);
const snapshot = structuredClone({view:original, get later() { original.fill(0); return original.buffer; }});
check(snapshot.view.join() === "1,2,3" && snapshot.later === snapshot.view.buffer &&
    original.join() === "0,0,0", "buffer copied on first visit");

const canvas = new OffscreenCanvas(1,1);
throws(() => structuredClone({get x(){structuredClone(canvas,{transfer:[canvas]});}}, {transfer:[canvas]}),
    "DataCloneError", "detached during serialization");
throws(() => structuredClone({get x(){throw new RangeError();}}, {transfer:[canvas]}),
    "RangeError", "detachment checked after graph");

const file = new File([new Uint8Array([0, 255, 128])],"ƒ",{type:"TEXT/PLAIN", lastModified:0});
const blob = file.slice(1);
for (const key of ["type", "lastModified", "name"]) Object.defineProperty(file, key, {get:poison});
const names = ["Blob","File","DOMException","Boolean","Number","String","BigInt","Object","RangeError"];
const originals = names.map(key => globalThis[key]);
let saved;
try {
    for (const key of names) delete globalThis[key];
    saved = structuredClone([file,blob,graph,exception,copy]);
} finally {
    for (let i=0;i<names.length;i++) globalThis[names[i]] = originals[i];
}
verify(saved[2], "captured intrinsics");
check(saved[0] instanceof File && saved[0].lastModified === 0 && saved[0].type === "text/plain" &&
    saved[0].name === "ƒ" && (await saved[0].bytes()).join() === "0,255,128", "File bytes");
check(saved[1] instanceof Blob && (await saved[1].bytes()).join() === "255,128", "Blob bytes");
check(saved[3] instanceof DOMException && saved[4] instanceof RangeError, "exception prototypes");
const changed = await saved[0].bytes();
changed.fill(0);
check((await file.bytes()).join() === "0,255,128" &&
    (await saved[0].bytes()).join() === "0,255,128", "independent Blob reads");
