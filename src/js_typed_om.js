// CSS Typed OM Level 1 (css-houdini-drafts@48dfca575). The private
// bootstrap shares value brands with other Windows of the same agent.
// Workers have the constructors and numeric factories, without the
// Window-only parser and property maps.
function installTypedOM(g, api) {
    "use strict";
    const get = WeakMap.prototype.get, set = WeakMap.prototype.set;
    const apply = Reflect.apply, construct = Reflect.construct, ownKeys = Reflect.ownKeys;
    const define = Object.defineProperty, create = Object.create, keys = Object.keys;
    const assign = Object.assign, descriptor = Object.getOwnPropertyDescriptor;
    const TypeError = g.TypeError, RangeError = g.RangeError, DOMException = g.DOMException;
    const map = __platform_slots("internals", new WeakMap());
    const token = create(null), hasOwn=Object.hasOwn;
    const iterator = Symbol.iterator, tag = Symbol.toStringTag;
    const lower = String.prototype.toLowerCase, wellFormed = String.prototype.toWellFormed;
    const includes = String.prototype.includes, starts = String.prototype.startsWith;
    const trim = String.prototype.trim, slice = String.prototype.slice;
    const append = Array.prototype.push, sort = Array.prototype.sort, join = Array.prototype.join;
    const copy = Array.prototype.slice, arrayFrom = Array.from;
    const finite = Number.isFinite, integer = Number.isInteger, fixed = Number.prototype.toFixed;
    const min = Math.min, max = Math.max, floor = Math.floor, abs = Math.abs;
    const arrayIncludes=Array.prototype.includes;
    const WeakMapCtor=WeakMap, WeakSetCtor=WeakSet, hasPair=WeakSet.prototype.has, addPair=WeakSet.prototype.add;
    const Proxy = g.Proxy, reflectGet = Reflect.get, reflectSet = Reflect.set;
    const reflectDefine = Reflect.defineProperty, reflectDelete = Reflect.deleteProperty;
    const reflectHas = Reflect.has, objectIs = Object.is;
    const str = v => `${v}`;
    const usv = v => apply(wellFormed,str(v),[]);
    const asciiLower = v => apply(lower,v,[]);
    function invalid(message = "Invalid CSS value") { throw new TypeError(message); }
    function syntax() { throw new DOMException("Invalid CSS syntax", "SyntaxError"); }
    function required(count, need = 1) { if (count < need) invalid("Missing required argument"); }
    function number(v) {
        const n = +v;
        if (!finite(n)) invalid("Expected a finite number");
        return n;
    }
    function object(v) { return v !== null && (typeof v === "object" || typeof v === "function"); }
    function read(v) {
        if (!object(v)) return;
        const record = apply(get,map,[v]);
        if (record && hasOwn(record,"typedStyle")) return record.typedStyle;
    }
    function write(v, state) {
        const record = create(null);
        record.typedStyle = state;
        apply(set,map,[v,record]);
        return v;
    }
    function need(v, kind) {
        const s = read(v);
        if (!s || s.kind !== kind) invalid("Illegal invocation");
        return s;
    }
    function operation(proto, key, fn) {
        define(proto,key,{__proto__:null,value:fn,writable:true,configurable:true,enumerable:true});
    }
    function expose(C) {
        const proto = C.prototype, names = ownKeys(proto);
        for (let i=0;i<names.length;i++) {
            const name = names[i];
            if (typeof name === "string" && name !== "constructor")
                define(proto,name,{__proto__:null,enumerable:true});
        }
        define(proto,tag,{__proto__:null,value:C.name,configurable:true});
        define(g,C.name,{__proto__:null,value:C,configurable:true,writable:true});
    }
    function push(array, value) {
        define(array,array.length,{__proto__:null,value,writable:true,enumerable:true,configurable:true});
    }
    function each(array, fn) {
        const out = [];
        for (let i=0;i<array.length;i++) push(out,fn(array[i],i));
        return out;
    }
    function sequence(input, convert) {
        if (!object(input)) invalid("Expected an iterable object");
        const out = [];
        for (const item of input) push(out,convert(item));
        return out;
    }
    // Web IDL #legacy-platform-object-internal-methods. A sequence is
    // private, including when Object.getOwnPropertyDescriptor observes it.
    function isIndex(p) {
        if (typeof p !== "string") return false;
        const n = +p;
        return integer(n) && n >= 0 && n < 4294967295 && str(n) === p;
    }
    function indexed(target, state, convert) {
        const list = state.items;
        function replace(i,v) {
            if (!convert) return false;
            const value = convert(v);
            if (i > list.length) throw new RangeError("Missing CSS value at an earlier index");
            if (i === list.length) push(list,value);
            else list[i] = value;
            return true;
        }
        const proxy = new Proxy(target,{
            __proto__:null,
            get(t,p,r) {
                if (isIndex(p) && +p<list.length) return list[+p];
                return reflectGet(t,p,r);
            },
            has(t,p) { return (isIndex(p) && +p<list.length) || reflectHas(t,p); },
            getOwnPropertyDescriptor(t,p) {
                if (isIndex(p)) return +p<list.length ?
                    {__proto__:null,value:list[+p],writable:!!convert,enumerable:true,configurable:true} : undefined;
                return descriptor(t,p);
            },
            set(t,p,v,r) {
                if (isIndex(p) && r===proxy) return replace(+p,v);
                return reflectSet(t,p,v,r);
            },
            defineProperty(t,p,d) {
                if (isIndex(p)) return !("get" in d || "set" in d) && replace(+p,d.value);
                return reflectDefine(t,p,d);
            },
            deleteProperty(t,p) {
                if (isIndex(p)) return +p>=list.length;
                return reflectDelete(t,p);
            },
            ownKeys(t) {
                const result=[], others=ownKeys(t);
                for (let i=0;i<list.length;i++) push(result,str(i));
                for (let i=0;i<others.length;i++) push(result,others[i]);
                return result;
            },
            preventExtensions() { return false; }
        });
        return write(proxy,state);
    }
    function iterable(C) {
        for (const method of ["entries","keys","values","forEach"])
            operation(C.prototype,method,Array.prototype[method]);
        define(C.prototype,iterator,{__proto__:null,value:Array.prototype.values,writable:true,configurable:true});
    }

    class CSSStyleValue {
        constructor() { if (arguments[0] !== token) invalid("Illegal constructor"); }
        toString() {
            const s = read(this);
            if (!s || !s.style) invalid("Illegal invocation");
            const text = serialize(s);
            // #stylevalue-serialization preserves the input spelling of a
            // parsed value, until an edit changes its representation.
            return s.original !== undefined && text===s.initial ? s.original : text;
        }
    }
    class CSSKeywordValue extends CSSStyleValue {
        constructor(value) {
            super(token);
            required(arguments.length);
            write(this,{__proto__:null,kind:"keyword",style:true,value:keyword(value)});
        }
        get value() { return need(this,"keyword").value; }
        set value(v) { need(this,"keyword").value=keyword(v); }
    }
    function keyword(v) {
        const text = usv(v);
        if (!text) invalid("Empty CSS keyword");
        return text;
    }
    function variable(v) {
        const name = usv(v);
        if (name[0]!=="-" || name[1]!=="-") invalid("Expected a custom property name");
        return name;
    }
    class CSSVariableReferenceValue {
        constructor(name, fallback = null) {
            required(arguments.length);
            const text = usv(name);
            if (fallback!==null) need(fallback,"unparsed");
            write(this,{__proto__:null,kind:"variable",value:variable(text),fallback});
        }
        get variable() { return need(this,"variable").value; }
        set variable(v) { need(this,"variable").value=variable(v); }
        get fallback() { return need(this,"variable").fallback; }
    }
    function segment(v) { return read(v)?.kind==="variable" ? v : usv(v); }
    class CSSUnparsedValue extends CSSStyleValue {
        constructor(members) {
            super(token);
            required(arguments.length);
            return indexed(this,{__proto__:null,kind:"unparsed",style:true,items:sequence(members,segment)},segment);
        }
        get length() { return need(this,"unparsed").items.length; }
    }
    iterable(CSSUnparsedValue);
    class CSSNumericArray {
        constructor() { invalid("Illegal constructor"); }
        get length() { return need(this,"numeric-array").items.length; }
    }
    iterable(CSSNumericArray);

    // #numeric-typing. Slots 0..6 are integer powers in the order of
    // CSSNumericBaseType. The last slot is the percentage hint, or -1.
    const bases = ["length","angle","time","frequency","resolution","flex","percent"];
    const units = create(null), factories = [];
    function dimensions(family, names, canonical, ratios) {
        for (let i=0;i<names.length;i++) {
            const label=names[i], key=asciiLower(label);
            const type=[0,0,0,0,0,0,0,-1];
            if (family >= 0) type[family]=1;
            units[key]={__proto__:null,type,base:canonical || key,ratio:ratios ? ratios[i] : 1};
            push(factories,label);
        }
    }
    dimensions(-1,["number"]);
    dimensions(6,["percent"]);
    dimensions(0,["cap","ch","em","ex","ic","lh","rcap","rch","rem","rex","ric","rlh",
        "vw","vh","vi","vb","vmin","vmax","svw","svh","svi","svb","svmin","svmax",
        "lvw","lvh","lvi","lvb","lvmin","lvmax","dvw","dvh","dvi","dvb","dvmin","dvmax",
        "cqw","cqh","cqi","cqb","cqmin","cqmax"]);
    dimensions(0,["px","cm","mm","Q","in","pt","pc"],"px",[1,96/2.54,96/25.4,96/101.6,96,96/72,16]);
    dimensions(1,["deg","grad","rad","turn"],"deg",[1,.9,180/Math.PI,360]);
    dimensions(2,["s","ms"],"s",[1,.001]);
    dimensions(3,["Hz","kHz"],"hz",[1,1000]);
    dimensions(4,["dppx","dpi","dpcm","x"],"dppx",[1,1/96,2.54/96,1]);
    dimensions(5,["fr"]);
    function unitName(text, constructing=false) {
        const unit=asciiLower(text);
        if (!units[unit]) {
            if (constructing) invalid("Unknown CSS unit");
            syntax();
        }
        return unit;
    }
    function withHint(type,hint) {
        if (type[7]===hint) return type;
        const out=apply(copy,type,[]);
        out[7]=hint;
        if (hint!==6) { out[hint]+=out[6]; out[6]=0; }
        return out;
    }
    function samePowers(a,b) {
        for (let i=0;i<7;++i) if (a[i]!==b[i]) return false;
        return true;
    }
    function combine(a,b,product) {
        if (a[7]!==b[7]) {
            if (a[7]!==-1 && b[7]!==-1) invalid("Conflicting percentage hints");
            if (a[7]===-1) a=withHint(a,b[7]);
            else b=withHint(b,a[7]);
        }
        if (product) {
            const out=apply(copy,a,[]);
            for (let i=0;i<7;i++) out[i]+=b[i];
            return out;
        }
        if (samePowers(a,b)) return a;
        if (a[6] || b[6]) {
            for (let i=0;i<6;i++) {
                if (!a[i] && !b[i]) continue;
                const left=withHint(a,i), right=withHint(b,i);
                if (samePowers(left,right)) return left;
            }
        }
        invalid("Incompatible CSS numeric types");
    }
    function inverted(type) {
        const out=apply(copy,type,[]);
        for (let i=0;i<7;i++) out[i]=-out[i];
        return out;
    }
    function numeric(v) {
        const s=read(v);
        if (!s || !s.type) invalid("Expected a CSSNumericValue");
        return s;
    }
    function numberish(v) { return read(v)?.type ? v : unitValue(number(v),"number"); }
    function unitValue(value,unit) {
        return write(create(CSSUnitValue.prototype),{__proto__:null,kind:"unit",style:true,
            unit,value,type:units[unit].type});
    }
    function numericItems(s) {
        if (!s.array)
            s.array=indexed(create(CSSNumericArray.prototype),
                {__proto__:null,kind:"numeric-array",items:s.items},null);
        return s.array;
    }
    function mathObject(value,kind,items) {
        if (!items.length) syntax();
        let type=numeric(items[0]).type;
        if (kind==="invert") type=inverted(type);
        else for (let i=1;i<items.length;i++) type=combine(type,numeric(items[i]).type,kind==="product");
        return write(value,{__proto__:null,kind,style:true,items,type});
    }
    function math(kind,items) {
        return mathObject(create(operators[kind].prototype),kind,items);
    }
    function unary(value,kind) {
        const s=numeric(value);
        if (s.kind===kind) return s.items[0];
        if (s.kind==="unit") {
            if (kind==="negate") return unitValue(-s.value,s.unit);
            if (s.unit==="number") {
                if (s.value===0) throw new RangeError("Cannot divide by zero");
                return unitValue(1/s.value,s.unit);
            }
        }
        return math(kind,[value]);
    }
    // Arithmetic flattens the receiver only. A same-unit reduction must be
    // left-to-right and must not alter an operand or its nested values.
    function arithmetic(receiver,kind,args,operation) {
        const s=numeric(receiver), values=each(args,numberish);
        const items=s.kind===kind ? apply(copy,s.items,[]) : [receiver];
        for (let i=0;i<values.length;i++)
            push(items,operation ? unary(values[i],operation) : values[i]);
        let unit=null, result;
        for (let i=0;i<items.length;i++) {
            const term=numeric(items[i]);
            if (term.kind!=="unit") return math(kind,items);
            if (kind==="product") {
                if (term.unit!=="number") {
                    if (unit!==null) return math(kind,items);
                    unit=term.unit;
                }
            } else if (unit===null) unit=term.unit;
            else if (unit!==term.unit) return math(kind,items);
            if (i===0) result=term.value;
            else if (kind==="sum") result+=term.value;
            else if (kind==="product") result*=term.value;
            else if (kind==="min") result=min(result,term.value);
            else result=max(result,term.value);
        }
        return unitValue(result,unit || "number");
    }
    // Structural identity preserves operand order. A work list avoids
    // consuming the interpreter stack for deep trees.
    function equal(a,b) {
        const pairs=[a,b], seen=new WeakMapCtor();
        for (let i=0;i<pairs.length;i+=2) {
            if (pairs[i]===pairs[i+1]) continue;
            const x=numeric(pairs[i]),y=numeric(pairs[i+1]);
            if (x.kind!==y.kind) return false;
            if (x.kind==="unit") {
                if (x.unit!==y.unit || x.value!==y.value) return false;
            } else {
                if (x.items.length!==y.items.length) return false;
                // Shared subexpressions form a DAG. Compare a given pair
                // of nodes only once, even in a repeatedly doubled sum.
                let compared=apply(get,seen,[x]);
                if (compared && apply(hasPair,compared,[y])) continue;
                if (!compared) { compared=new WeakSetCtor(); apply(set,seen,[x,compared]); }
                apply(addPair,compared,[y]);
                if (pairs.length+2*x.items.length>131072) invalid("Calculation too complex");
                for (let j=0;j<x.items.length;j++) {
                    push(pairs,x.items[j]); push(pairs,y.items[j]);
                }
            }
        }
        return true;
    }

    // #numeric-value. Canonical units are the basis of the sum, but
    // percentages keep their own units even after type inference.
    function term(n,powers) {
        const names=keys(powers);
        apply(sort,names,[]);
        let key="";
        for (let i=0;i<names.length;i++) key+=names[i]+powers[names[i]]+";";
        return {__proto__:null,n,powers,key};
    }
    function productPowers(a,b) {
        const result=assign(create(null),a), names=keys(b);
        for (let i=0;i<names.length;i++) {
            const name=names[i], power=(result[name] || 0) + b[name];
            if (power===0) delete result[name];
            else result[name]=power;
        }
        return result;
    }
    function convertTerms(s,budget,depth=0) {
        // A product of short sums can have exponentially many terms.
        // Bound expansion, including subexpressions shared by reference.
        if (depth>96 || --budget.nodes<0) invalid("Calculation too complex");
        if (s.kind==="unit") {
            const powers=create(null), info=units[s.unit];
            if (s.unit!=="number") powers[info.base]=1;
            return [term(s.value*info.ratio,powers)];
        }
        const items=s.items;
        const parts=i=>convertTerms(numeric(items[i]),budget,depth+1);
        if (s.kind==="negate") {
            const values=parts(0);
            for (let i=0;i<values.length;i++) values[i].n=-values[i].n;
            return values;
        }
        if (s.kind==="invert") {
            const values=parts(0);
            if (values.length!==1) invalid();
            const v=values[0], names=keys(v.powers);
            for (let i=0;i<names.length;i++) v.powers[names[i]]*=-1;
            return [term(1/v.n,v.powers)];
        }
        if (s.kind==="sum") {
            const result=[], seen=create(null);
            for (let i=0;i<items.length;i++) {
                const values=parts(i);
                for (let j=0;j<values.length;j++) {
                    const part=values[j], old=seen[part.key];
                    if (old) old.n+=part.n;
                    else { seen[part.key]=part; push(result,part); }
                }
            }
            return result;
        }
        if (s.kind==="product") {
            let values=parts(0);
            for (let i=1;i<items.length;i++) {
                const other=parts(i), out=[];
                budget.products-=values.length*other.length;
                if (budget.products<0) invalid("Calculation expands to too many terms");
                for (let j=0;j<values.length;j++) for (let k=0;k<other.length;k++) {
                    const a=values[j],b=other[k];
                    push(out,term(a.n*b.n,productPowers(a.powers,b.powers)));
                }
                values=out;
            }
            return values;
        }
        const first=parts(0);
        if (first.length!==1) invalid();
        const a=first[0]; let mid;
        for (let i=1;i<items.length;i++) {
            const next=parts(i);
            if (next.length!==1 || next[0].key!==a.key) invalid();
            const b=next[0].n;
            if (s.kind==="min") a.n=min(a.n,b);
            else if (s.kind==="max") a.n=max(a.n,b);
            else if (i===1) mid=b;
            else a.n=max(a.n,min(mid,b));
        }
        return first;
    }
    function asUnits(s) {
        const values=convertTerms(s,{__proto__:null,nodes:65536,products:16384});
        return each(values,part=>{
            const list=keys(part.powers);
            if (list.length>1 || (list.length && part.powers[list[0]]!==1)) invalid("Complex unit");
            return unitValue(part.n,list[0] || "number");
        });
    }
    function toSum(s,wanted) {
        const targets=each(wanted,v=>unitName(v));
        const values=asUnits(s);
        if (!targets.length) {
            apply(sort,values,[(a,b)=>numeric(a).unit<numeric(b).unit ? -1 :
                numeric(a).unit>numeric(b).unit ? 1 : 0]);
            return math("sum",values);
        }
        const result=[];
        let remaining=values.length;
        for (let i=0;i<targets.length;i++) {
            const key=targets[i], info=units[key];
            let n=0;
            for (let j=0;j<values.length;j++) if (values[j]) {
                const item=numeric(values[j]);
                if (item.unit!==info.base) continue;
                n+=item.value/info.ratio;
                values[j]=null;
                remaining--;
            }
            push(result,unitValue(n,key));
        }
        if (remaining) invalid("Not all units can be converted");
        return math("sum",result);
    }

    class CSSNumericValue extends CSSStyleValue {
        constructor() { super(arguments[0]); }
        add(...values) { return arithmetic(this,"sum",values); }
        sub(...values) { return arithmetic(this,"sum",values,"negate"); }
        mul(...values) { return arithmetic(this,"product",values); }
        div(...values) { return arithmetic(this,"product",values,"invert"); }
        min(...values) { return arithmetic(this,"min",values); }
        max(...values) { return arithmetic(this,"max",values); }
        equals(...values) {
            numeric(this);
            const args=each(values,numberish);
            for (let i=0;i<args.length;i++) if (!equal(this,args[i])) return false;
            return true;
        }
        to(unit) {
            const s=numeric(this);
            required(arguments.length);
            const name=unitName(usv(unit)), info=units[name];
            if (s.kind==="unit" && s.unit===name) return unitValue(s.value,name);
            const items=asUnits(s);
            if (items.length!==1 || numeric(items[0]).unit!==info.base) invalid("Incompatible unit");
            return unitValue(numeric(items[0]).value/info.ratio,name);
        }
        toSum(...units) { return toSum(numeric(this),each(units,usv)); }
        type() {
            const t=numeric(this).type, result={};
            for (let i=0;i<7;i++) if (t[i]) operation(result,bases[i],t[i]);
            if (t[7]!==-1) operation(result,"percentHint",bases[t[7]]);
            return result;
        }
    }
    class CSSUnitValue extends CSSNumericValue {
        constructor(value,unit) {
            super(token);
            required(arguments.length,2);
            const n=number(value), name=unitName(usv(unit),true);
            write(this,{__proto__:null,kind:"unit",style:true,value:n,unit:name,type:units[name].type});
        }
        get value() { return need(this,"unit").value; }
        set value(v) { need(this,"unit").value=number(v); }
        get unit() { return need(this,"unit").unit; }
    }
    class CSSMathValue extends CSSNumericValue {
        constructor() { super(arguments[0]); }
        get operator() {
            const s=numeric(this);
            if (s.kind==="unit") invalid("Expected a math value");
            return s.kind;
        }
    }
    class CSSMathSum extends CSSMathValue {
        constructor(...args) { super(token); mathObject(this,"sum",each(args,numberish)); }
        get values() { return numericItems(need(this,"sum")); }
    }
    class CSSMathProduct extends CSSMathValue {
        constructor(...args) { super(token); mathObject(this,"product",each(args,numberish)); }
        get values() { return numericItems(need(this,"product")); }
    }
    class CSSMathMin extends CSSMathValue {
        constructor(...args) { super(token); mathObject(this,"min",each(args,numberish)); }
        get values() { return numericItems(need(this,"min")); }
    }
    class CSSMathMax extends CSSMathValue {
        constructor(...args) { super(token); mathObject(this,"max",each(args,numberish)); }
        get values() { return numericItems(need(this,"max")); }
    }
    class CSSMathNegate extends CSSMathValue {
        constructor(arg) { super(token); required(arguments.length); mathObject(this,"negate",[numberish(arg)]); }
        get value() { return need(this,"negate").items[0]; }
    }
    class CSSMathInvert extends CSSMathValue {
        constructor(arg) { super(token); required(arguments.length); mathObject(this,"invert",[numberish(arg)]); }
        get value() { return need(this,"invert").items[0]; }
    }
    class CSSMathClamp extends CSSMathValue {
        constructor(lower,value,upper) {
            super(token); required(arguments.length,3);
            mathObject(this,"clamp",[numberish(lower),numberish(value),numberish(upper)]);
        }
        get lower() { return need(this,"clamp").items[0]; }
        get value() { return need(this,"clamp").items[1]; }
        get upper() { return need(this,"clamp").items[2]; }
    }
    const operators={__proto__:null,sum:CSSMathSum,product:CSSMathProduct,min:CSSMathMin,max:CSSMathMax,
        negate:CSSMathNegate,invert:CSSMathInvert,clamp:CSSMathClamp};

    // CSSOM #serialize-a-css-value uses base ten, no exponent, at most
    // six fractional digits. toFixed alone emits an exponent for 1e21+.
    function decimal(n) {
        if (!n) return "0";
        if (n<0) {
            const positive=decimal(-n);
            return positive==="0" ? positive : "-"+positive;
        }
        if (!finite(n)) return n!==n ? "NaN" : "infinity";
        if (n>=1e21) {
            const text=str(n);
            let digits="", i=0;
            for (;i<text.length && text[i]!=="e";i++) if (text[i]!==".") digits+=text[i];
            const exponent=+apply(slice,text,[i+1]);
            while (digits.length<=exponent) digits+="0";
            return digits;
        }
        if (integer(n)) return str(n);
        const text=apply(fixed,n,[6]);
        let i=text.length;
        while (text[i-1]==="0") --i;
        if (text[i-1]===".") --i;
        return apply(slice,text,[0,i]);
    }
    function unitText(s) {
        const suffix=s.unit==="number" ? "" : s.unit==="percent" ? "%" : s.unit;
        return finite(s.value) ? decimal(s.value)+suffix :
            "calc("+decimal(s.value)+(suffix ? " * 1"+suffix : "")+")";
    }
    function expression(s, budget, depth=0, bare=false) {
        if (depth>96 || --budget.left<0) invalid("Calculation too complex");
        if (s.kind==="unit") return unitText(s);
        const kind=s.kind, items=s.items;
        if (kind==="min" || kind==="max" || kind==="clamp") {
            const pieces=each(items,item=>expression(numeric(item),budget,depth+1,true));
            return kind+"("+apply(join,pieces,[", "])+")";
        }
        let text=bare ? "" : depth ? "(" : "calc(";
        if (kind==="invert") text+="1 / ";
        else if (kind==="negate") text+="-";
        for (let i=0;i<items.length;i++) {
            let next=numeric(items[i]);
            if (i) {
                if (kind==="sum" && next.kind==="negate") {
                    text+=" - "; next=numeric(next.items[0]);
                } else if (kind==="product" && next.kind==="invert") {
                    text+=" / "; next=numeric(next.items[0]);
                } else text+=kind==="sum" ? " + " : " * ";
            }
            text+=expression(next,budget,depth+1);
        }
        return bare ? text : text+")";
    }
    const numberText=s=>expression(s,{__proto__:null,left:65536});
    function unparsedText(s, budget, depth) {
        if (depth>96) invalid("Circular or deeply nested variable fallback");
        let result="";
        for (let i=0;i<s.items.length;i++) {
            const item=s.items[i];
            if (--budget.left<0) invalid("Too many CSS tokens");
            if (typeof item==="string") result+=item;
            else {
                const ref=need(item,"variable");
                result+="var("+ref.value;
                if (ref.fallback!==null)
                    result+=", "+unparsedText(need(ref.fallback,"unparsed"),budget,depth+1);
                result+=")";
            }
        }
        return result;
    }
    function serialize(s) {
        if (s.type) return numberText(s);
        if (s.kind==="unparsed") return unparsedText(s,{__proto__:null,left:65536},0);
        if (s.color) return colorText(s);
        if (s.transform) return transformText(s);
        return s.value;
    }
    function parsed(value, source) {
        const s=read(value);
        s.original=source;
        s.initial=serialize(s);
        return value;
    }

    // CSS Syntax #parse-a-component-value, CSS Values 4 #calc-syntax,
    // Typed OM #reify-numeric. The native tokenizer preserves whitespace
    // around + and - and decodes escaped units and function names.
    function numericLeaf(t, inMath) {
        if (!t || typeof t==="string") syntax();
        if (t[0]==="n") {
            const unit=unitName(t[2]), info=units[unit];
            return inMath ? unitValue(t[1]*info.ratio,info.base) : unitValue(t[1],unit);
        }
        if (inMath && t[0]==="i") {
            const name=asciiLower(t[1]);
            if (name==="pi") return unitValue(Math.PI,"number");
            if (name==="e") return unitValue(Math.E,"number");
            if (name==="infinity" || name==="-infinity" || name==="nan")
                return unitValue(name==="nan" ? NaN : name==="infinity" ? Infinity : -Infinity,"number");
        }
        if (t[0]!=="f" || (!inMath && !t[1])) syntax();
        const name=t[1], input=t[2];
        let pos=0;
        function skip() { while (input[pos]===" ") pos++; }
        function value() {
            skip();
            const item=numericLeaf(input[pos++],true);
            skip();
            return item;
        }
        function product() {
            const factors=[value()];
            while (input[pos]==="*" || input[pos]==="/") {
                const op=input[pos++], v=value();
                push(factors,op==="*" ? v : math("invert",[v]));
            }
            if (factors.length===1) return factors[0];
            const result=math("product",factors);
            // CSS Values 4 #calc-simplification. Collapse a single
            // compatible unit after factors and reciprocals cancel.
            const state=numeric(result);
            if (factors.length===2) {
                const a=numeric(factors[0]), b=numeric(factors[1]);
                const scalar=a.unit==="number" ? a : b.unit==="number" ? b : null;
                const sum=scalar===a ? b : a;
                if (scalar && sum.kind==="sum") {
                    let simple=true;
                    for (let i=0;i<sum.items.length;i++) if (numeric(sum.items[i]).kind!=="unit") simple=false;
                    if (simple) return math("sum",each(sum.items,item=>{
                        const x=numeric(item);
                        return unitValue(x.value*scalar.value,x.unit);
                    }));
                }
            }
            for (let i=0;i<factors.length;i++) {
                const f=numeric(factors[i]);
                if (f.kind!=="unit" && !(f.kind==="invert" && numeric(f.items[0]).kind==="unit")) return result;
            }
            const terms=convertTerms(state,{__proto__:null,nodes:65536,products:16384});
            const powers=keys(terms[0].powers);
            if (powers.length===0 || (powers.length===1 && terms[0].powers[powers[0]]===1))
                return unitValue(terms[0].n,powers[0] || "number");
            return result;
        }
        function sum() {
            const values=[], indices=create(null);
            function add(v,subtract) {
                const item=numeric(v);
                if (item.kind==="unit") {
                    const slot=indices[item.unit];
                    if (slot!==undefined) {
                        const old=numeric(values[slot]);
                        const n=old.kind==="negate" ? -numeric(old.items[0]).value : old.value;
                        values[slot]=unitValue(n+(subtract ? -item.value : item.value),item.unit);
                        return;
                    }
                    indices[item.unit]=values.length;
                }
                push(values,subtract ? math("negate",[v]) : v);
            }
            add(product(),false);
            while (input[pos]==="+" || input[pos]==="-") {
                if (input[pos-1]!==" " || input[pos+1]!==" ") syntax();
                const op=input[pos++];
                add(product(),op==="-");
            }
            return values.length===1 ? values[0] : math("sum",values);
        }
        const result=sum();
        if (name==="" || name==="calc") {
            if (pos!==input.length) syntax();
            return name && numeric(result).kind==="unit" ? math("sum",[result]) : result;
        }
        if (name!=="min" && name!=="max" && name!=="clamp") syntax();
        const items=[result];
        while (input[pos]===",") {pos++;push(items,sum());}
        if (pos!==input.length || (name==="clamp" && items.length!==3)) syntax();
        return math(name,items);
    }
    function parseNumeric(text) {
        const input=api.tokens(text);
        if (!input || input.length!==1) syntax();
        try { return parsed(numericLeaf(input[0],false),text); }
        catch (_) { syntax(); }
    }
    if (api.tokens) operation(CSSNumericValue,"parse",{parse(cssText) {
        required(arguments.length);
        return parseNumeric(usv(cssText));
    }}.parse);

    // CSS Typed OM 1 #colorvalue-objects. Web IDL converts every argument
    // before running the constructor. Raw fractions are percentages, while
    // CSS.number(1) in RGB is one channel level out of 255.
    function keywordish(v) {
        return read(v)?.kind==="keyword" ? v : new CSSKeywordValue(usv(v));
    }
    function pure(type,dimension) {
        if (type[7]!==-1 && !(dimension===6 && type[7]===6)) return false;
        for (let i=0;i<7;++i) if (type[i] !== (i===dimension ? 1 : 0)) return false;
        return true;
    }
    function channelInput(v,mode) {
        const state=read(v);
        if (state?.type) return v;
        // CSSHWB's hue is a CSSNumericValue. Its other members and
        // CSSColor.alpha are CSSNumberish, without a keyword alternative.
        if (mode==="H") invalid("Expected a CSSNumericValue");
        if (mode==="P" || typeof v==="number") return number(v);
        return state?.kind==="keyword" ? v : usv(v);
    }
    function rectify(v,mode) {
        if (typeof v==="number") {
            if (mode==="n") return unitValue(v,"number");
            if (mode==="h") return unitValue(v,"deg");
            return unitValue(v*100,"percent");
        }
        if (typeof v==="string") v=new CSSKeywordValue(v);
        const s=read(v), type=s.type;
        if (s.kind==="keyword" && asciiLower(s.value)==="none") return v;
        if (mode==="h" || mode==="H") {
            if (type && pure(type,1)) return v;
            invalid("Expected an angle");
        }
        if (type && ((mode!=="n" && pure(type,6)) ||
            ((mode==="n" || mode==="r") && pure(type,-1)))) return v;
        syntax();
    }
    class CSSColorValue extends CSSStyleValue {
        constructor() { super(arguments[0]===token ? token : null); }
    }
    const colorModels=create(null);
    function initColor(target,kind,a,b,c,alpha) {
        const modes=colorModels[kind].modes;
        const items=[channelInput(a,modes[0]),channelInput(b,modes[1]),
            channelInput(c,modes[2]),channelInput(alpha,modes[3])];
        for (let i=0;i<4;i++) items[i]=rectify(items[i],modes[i]);
        write(target,{__proto__:null,kind,color:true,style:true,items});
    }
    class CSSRGB extends CSSColorValue {
        constructor(r,g,b,alpha=1) {super(token); required(arguments.length,3); initColor(this,"rgb",r,g,b,alpha);}
    }
    class CSSHSL extends CSSColorValue {
        constructor(h,s,l,alpha=1) {super(token); required(arguments.length,3); initColor(this,"hsl",h,s,l,alpha);}
    }
    class CSSHWB extends CSSColorValue {
        constructor(h,w,b,alpha=1) {super(token); required(arguments.length,3); initColor(this,"hwb",h,w,b,alpha);}
    }
    class CSSLab extends CSSColorValue {
        constructor(l,a,b,alpha=1) {super(token); required(arguments.length,3); initColor(this,"lab",l,a,b,alpha);}
    }
    class CSSLCH extends CSSColorValue {
        constructor(l,c,h,alpha=1) {super(token); required(arguments.length,3); initColor(this,"lch",l,c,h,alpha);}
    }
    class CSSOKLab extends CSSColorValue {
        constructor(l,a,b,alpha=1) {super(token); required(arguments.length,3); initColor(this,"oklab",l,a,b,alpha);}
    }
    class CSSOKLCH extends CSSColorValue {
        constructor(l,c,h,alpha=1) {super(token); required(arguments.length,3); initColor(this,"oklch",l,c,h,alpha);}
    }
    function registerColor(C,kind,fields,modes) {
        colorModels[kind]={__proto__:null,proto:C.prototype,modes};
        for (let i=0;i<4;++i) {
            const name=i===3 ? "alpha" : fields[i], mode=modes[i];
            const descriptor=Object.getOwnPropertyDescriptor({
                get [name]() {return need(this,kind).items[i];},
                set [name](v) {
                    const s=need(this,kind);
                    s.items[i]=rectify(channelInput(v,mode),mode);
                }
            },name);
            define(C.prototype,name,descriptor);
        }
    }
    registerColor(CSSRGB,"rgb","rgb","rrrp");
    registerColor(CSSHSL,"hsl","hsl","hppp");
    registerColor(CSSHWB,"hwb","hwb","HPPP");
    registerColor(CSSLab,"lab","lab","pnnp");
    registerColor(CSSLCH,"lch","lch","pphp");
    registerColor(CSSOKLab,"oklab","lab","pnnp");
    registerColor(CSSOKLCH,"oklch","lch","pphp");

    // Web IDL #js-observable-arrays. Use an actual array target for
    // IsArray, native Array methods and the non-configurable length.
    // Assignment to channels mutates the existing observable object.
    function channelList(values) {
        const list=sequence(values,v=>channelInput(v,"p"));
        return each(list,v=>rectify(v,"p"));
    }
    function observeChannels(values) {
        function store(p,v) {
            if (p==="length") {
                const n=v>>>0;
                if (n!==+v) throw new RangeError("Invalid array length");
                if (n>values.length) return false;
                values.length=n;
                return true;
            }
            if (+p>values.length) return false;
            const value=rectify(channelInput(v,"p"),"p");
            if (+p>values.length) return false;
            return reflectDefine(values,p,{__proto__:null,value,writable:true,enumerable:true,configurable:true});
        }
        return new Proxy(values,{
            __proto__:null,
            set(t,p,v,r) {
                if (p==="length" || isIndex(p)) return store(p,v);
                return reflectSet(t,p,v,r);
            },
            defineProperty(t,p,d) {
                const length=p==="length";
                if (!length && !isIndex(p)) return reflectDefine(t,p,d);
                if ("get" in d || "set" in d || d.writable===false ||
                    d.configurable===length || d.enumerable===length) return false;
                return !("value" in d) || store(p,d.value);
            },
            deleteProperty(t,p) {
                if (p==="length") return false;
                if (!isIndex(p)) return reflectDelete(t,p);
                if (+p!==values.length-1) return false;
                --values.length;
                return true;
            },
            preventExtensions() {return false;}
        });
    }
    class CSSColor extends CSSColorValue {
        constructor(colorSpace,channels,alpha=1) {
            super(token); required(arguments.length,2);
            const space=read(colorSpace)?.kind==="keyword" ? colorSpace : usv(colorSpace);
            const values=sequence(channels,v=>channelInput(v,"p"));
            const opacity=channelInput(alpha,"P");
            const name=keywordish(space), items=each(values,v=>rectify(v,"p"));
            write(this,{__proto__:null,kind:"color",color:true,style:true,
                name,items,array:observeChannels(items),alpha:rectify(opacity,"P")});
        }
        get colorSpace() {return need(this,"color").name;}
        set colorSpace(v) {need(this,"color").name=keywordish(v);}
        get channels() {return need(this,"color").array;}
        set channels(v) {
            const items=need(this,"color").items, list=channelList(v);
            items.length=0;
            for (let i=0;i<list.length;i++) push(items,list[i]);
        }
        get alpha() {return need(this,"color").alpha;}
        set alpha(v) {need(this,"color").alpha=rectify(channelInput(v,"P"),"P");}
    }
    // Typed OM's color stringifiers are still open in Level 1. Preserve
    // the specified channel types using CSS Color 4 modern syntax, which
    // also gives Canvas a value to parse through its DOMString union arm.
    function channelText(value) {
        const s=read(value);
        if (s.type) return numberText(s);
        return asciiLower(s.value)==="none" ? "none" : escapeIdent(s.value);
    }
    function colorText(s) {
        const generic=s.kind==="color", count=generic ? s.items.length : 3;
        let text=s.kind+"(";
        if (generic) text+=escapeIdent(need(s.name,"keyword").value);
        for (let i=0;i<count;i++) {
            if (i || generic) text+=" ";
            text+=channelText(s.items[i]);
        }
        const alpha=generic ? s.alpha : s.items[3], a=read(alpha);
        if (a.kind!=="unit" || a.value!==100 || a.unit!=="percent") text+=" / "+channelText(alpha);
        return text+")";
    }
    const codeUnit=String.prototype.charCodeAt, hex=Number.prototype.toString;
    function escapeIdent(value) {
        // CSSOM #serialize-an-identifier. Also available for worker values.
        let out="";
        for(let i=0;i<value.length;++i) {
            const code=apply(codeUnit,value,[i]), ch=value[i];
            if (code===0) out+="\ufffd";
            else if (code<=31 || code===127 ||
                (ch>="0" && ch<="9" && (!i || i===1 && value[0]==="-")))
                out+="\\"+apply(hex,code,[16])+" ";
            else if (code>=128 || (ch>="A" && ch<="Z") || (ch>="a" && ch<="z") ||
                (ch>="0" && ch<="9") || ch==="_" || ch==="-" && value.length>1) out+=ch;
            else out+="\\"+ch;
        }
        return out;
    }

    // Typed OM #reify-a-color-value and CSS Color 4 ``5,7–10. Preserve
    // RGB channel numbers versus percentages. Other interfaces have
    // specific numeric types, so convert using the space's reference range.
    const colorSpaces=["srgb","srgb-linear","display-p3","display-p3-linear",
        "a98-rgb","prophoto-rgb","rec2020","xyz","xyz-d50","xyz-d65"];
    function parseColorChannel(token,kind,i,legacy) {
        if (!token || typeof token==="string") syntax();
        if (token[0]==="i" && asciiLower(token[1])==="none" && !legacy) return new CSSKeywordValue("none");
        let scalar=numeric(numericLeaf(token,false));
        if (scalar.kind!=="unit") {
            const values=asUnits(scalar);
            if (values.length!==1) syntax();
            scalar=numeric(values[0]);
        }
        const unit=scalar.unit, value=scalar.value;
        if (i!==3 && ((kind==="hsl" || kind==="hwb") && i===0 ||
            (kind==="lch" || kind==="oklch") && i===2)) {
            if (unit!=="number" && !pure(scalar.type,1)) syntax();
            return unitValue(value,unit==="number" ? "deg" : unit);
        }
        if (unit!=="number" && unit!=="percent") syntax();
        const pct=unit==="percent";
        if (i===3) return unitValue(max(0,min(100,pct ? value : value*100)),"percent");
        if (kind==="rgb") return unitValue(max(0,min(pct ? 100 : 255,value)),unit);
        if (kind==="color") return unitValue(pct ? value : value*100,"percent");
        if (kind==="hsl" || kind==="hwb") {
            if (legacy && !pct) syntax();
            return unitValue(kind==="hsl" && i===1 ? max(0,value) : value,"percent");
        }
        const ok=kind==="oklab" || kind==="oklch";
        if (i===0) return unitValue(min(100,max(0,pct || !ok ? value : value*100)),"percent");
        if (kind==="lab" || kind==="oklab")
            return unitValue(pct ? value/100*(ok ? .4 : 125) : value,"number");
        return unitValue(max(0,pct ? value : value/(ok ? .4 : 150)*100),"percent");
    }
    function reifyColor(t) {
        if (!t || typeof t==="string") syntax();
        if (t[0]==="h" || t[0]==="i") {
            const value=api.namedColor(t[1],t[0]);
            if (typeof value==="string") return new CSSKeywordValue(value);
            if (!value) syntax();
            return new CSSRGB(unitValue(value[0],"number"),unitValue(value[1],"number"),
                unitValue(value[2],"number"),value[3]/255);
        }
        if (t[0]!=="f") syntax();
        let kind=t[1];
        if (kind==="rgba") kind="rgb";
        if (kind==="hsla") kind="hsl";
        if (!colorModels[kind] && kind!=="color") syntax();
        const args=t[2], count=args.length;
        let pos=0, space=null;
        function peek() {return pos<count ? args[pos] : undefined;}
        function skip() {while (peek()===" ") ++pos;}
        function take() {
            skip(); const value=peek();
            if (typeof value!=="object" || !value) syntax();
            pos++;skip();return value;
        }
        if (kind==="color") {
            const name=take();
            if (name[0]!=="i") syntax();
            space=asciiLower(name[1]);
            if (!apply(arrayIncludes,colorSpaces,[space])) syntax();
        }
        const first=take();
        const legacy=peek()===",";
        if (legacy && kind!=="rgb" && kind!=="hsl") syntax();
        const items=[parseColorChannel(first,kind,0,legacy)];
        for (let i=1;i<3;++i) {
            if (legacy && peek()!==",") syntax();
            if (legacy) ++pos;
            const value=parseColorChannel(take(),kind,i,legacy);
            if (legacy && kind==="rgb" && numeric(value).unit!==numeric(items[0]).unit) syntax();
            push(items,value);
        }
        let alpha=unitValue(100,"percent");
        if (pos<count) {
            if (peek()!==(legacy ? "," : "/")) syntax();
            pos++;
            alpha=parseColorChannel(take(),kind,3,legacy);
        }
        if (pos!==count) syntax();
        if (space!==null) return write(create(CSSColor.prototype),{__proto__:null,
            kind,color:true,style:true,name:new CSSKeywordValue(space),
            items,array:observeChannels(items),alpha});
        push(items,alpha);
        return write(create(colorModels[kind].proto),{__proto__:null,kind,color:true,style:true,items});
    }
    if (api.tokens) operation(CSSColorValue,"parse",{parse(cssText) {
        required(arguments.length);
        const list=api.tokens(usv(cssText));
        if (!list || list.length!==1) syntax();
        try { return reifyColor(list[0]); } catch (_) { syntax(); }
    }}.parse);

    // CSS Typed OM #transformvalue-objects. Reuse Geometry 1's private
    // matrices to preserve the 2D flag, including for 3D identity matrices.
    const matrices=g.__typedMatrixOps, numericTo=CSSNumericValue.prototype.to;
    delete g.__typedMatrixOps;
    const tan=Math.tan, radians=Math.PI/180;
    function asLength(v, percentages) {
        const type=numeric(v).type;
        if (pure(type,0) || (percentages && (pure(type,6) ||
            (type[7]===0 && samePowers(type,units.px.type))))) return v;
        invalid("Expected a CSS length");
    }
    function asAngle(v) {
        if (!pure(numeric(v).type,1)) invalid("Expected a CSS angle");
        return v;
    }
    function asScalar(v) {
        const value=numberish(v);
        if (!pure(numeric(value).type,-1)) invalid("Expected a CSS number");
        return value;
    }
    function perspectiveLength(v) {
        if (read(v)?.type) return asLength(v,false);
        const value=keywordish(v);
        if (asciiLower(read(value).value)!=="none") invalid("Expected a length or none");
        return value;
    }
    function component(v) { need(v,"component"); return v; }
    function componentState(name,is2D) {
        return {__proto__:null,kind:"component",name,is2D};
    }
    function componentField(C,name,key,convert) {
        function state(v) {
            const s=need(v,"component");
            if (s.name!==name) invalid("Illegal invocation");
            return s;
        }
        define(C.prototype,key,{__proto__:null,configurable:true,enumerable:true,
            get(){ return state(this)[key]; },
            set(value){ state(this)[key]=convert(value); }
        });
    }
    class CSSTransformComponent {
        constructor() { if (arguments[0]!==token) invalid("Illegal constructor"); }
        get is2D() { return need(this,"component").is2D; }
        set is2D(v) {
            const s=need(this,"component");
            if (s.name==="translate" || s.name==="rotate" || s.name==="scale" || s.name==="matrix")
                s.is2D=!!v;
        }
        toMatrix() {
            const item=need(this,"component");
            return matrices.create(componentMatrix(item),item.is2D);
        }
        toString() { return componentText(need(this,"component")); }
    }
    class CSSTranslate extends CSSTransformComponent {
        constructor(x,y,z=undefined) {
            super(token);required(arguments.length,2);
            const s=componentState("translate",z===undefined);
            s.x=asLength(x,true);s.y=asLength(y,true);
            s.z=s.is2D ? unitValue(0,"px") : asLength(z,false);
            write(this,s);
        }
    }
    componentField(CSSTranslate,"translate","x",v=>asLength(v,true));
    componentField(CSSTranslate,"translate","y",v=>asLength(v,true));
    componentField(CSSTranslate,"translate","z",v=>asLength(v,false));
    class CSSRotate extends CSSTransformComponent {
        constructor(x,...other) {
            super(token);
            if (arguments.length!==1 && arguments.length<4) invalid("Expected an angle or axis and angle");
            const s=componentState("rotate",arguments.length===1);
            if (s.is2D) {
                s.angle=asAngle(x);
                s.x=unitValue(0,"number");s.y=unitValue(0,"number");s.z=unitValue(1,"number");
            } else {
                const a=numberish(x), b=numberish(other[0]), c=numberish(other[1]);
                s.angle=asAngle(other[2]);
                s.x=asScalar(a);s.y=asScalar(b);s.z=asScalar(c);
            }
            write(this,s);
        }
    }
    class CSSScale extends CSSTransformComponent {
        constructor(x,y,z=undefined) {
            super(token);required(arguments.length,2);
            const s=componentState("scale",z===undefined);
            const a=numberish(x), b=numberish(y), c=s.is2D ? unitValue(1,"number") : numberish(z);
            s.x=asScalar(a);s.y=asScalar(b);s.z=asScalar(c);
            write(this,s);
        }
    }
    for (const key of ["x","y","z"]) {
        componentField(CSSRotate,"rotate",key,asScalar);
        componentField(CSSScale,"scale",key,asScalar);
    }
    componentField(CSSRotate,"rotate","angle",asAngle);
    class CSSSkew extends CSSTransformComponent {
        constructor(ax,ay) {
            super(token);required(arguments.length,2);
            const s=componentState("skew",true);
            s.ax=asAngle(ax);s.ay=asAngle(ay);
            write(this,s);
        }
    }
    class CSSSkewX extends CSSTransformComponent {
        constructor(ax) {
            super(token);required(arguments.length);
            const s=componentState("skewX",true);
            s.ax=asAngle(ax);write(this,s);
        }
    }
    class CSSSkewY extends CSSTransformComponent {
        constructor(ay) {
            super(token);required(arguments.length);
            const s=componentState("skewY",true);
            s.ay=asAngle(ay);write(this,s);
        }
    }
    componentField(CSSSkew,"skew","ax",asAngle);
    componentField(CSSSkew,"skew","ay",asAngle);
    componentField(CSSSkewX,"skewX","ax",asAngle);
    componentField(CSSSkewY,"skewY","ay",asAngle);
    class CSSPerspective extends CSSTransformComponent {
        constructor(length) {
            super(token);required(arguments.length);
            const s=componentState("perspective",false);
            s.length=perspectiveLength(length);write(this,s);
        }
    }
    componentField(CSSPerspective,"perspective","length",perspectiveLength);
    class CSSMatrixComponent extends CSSTransformComponent {
        constructor(matrix, options=undefined) {
            super(token);required(arguments.length);
            const state=matrices.state(matrix,false);
            if (options!=null && !object(options)) invalid("Expected CSSMatrixComponentOptions");
            const two=options?.is2D;
            const s=componentState("matrix",two===undefined ? state.is2D : !!two);
            s.matrix=state.writable ? matrix : matrices.create(state.m,state.is2D);
            write(this,s);
        }
    }
    componentField(CSSMatrixComponent,"matrix","matrix",v=>{matrices.state(v,true);return v;});
    class CSSTransformValue extends CSSStyleValue {
        constructor(transforms) {
            super(token);required(arguments.length);
            const items=sequence(transforms,component);
            if (!items.length) invalid("A transform list must contain at least one component");
            return indexed(this,{__proto__:null,style:true,kind:"transforms",transform:true,items},component);
        }
        get length() { return need(this,"transforms").items.length; }
        get is2D() {
            const list=need(this,"transforms").items;
            for (let i=0;i<list.length;i++) if (!read(list[i]).is2D) return false;
            return true;
        }
        toMatrix() {
            const list=need(this,"transforms").items, out=matrices.elements2D(1,0,0,1,0,0);
            let two=true;
            for (let i=0;i<list.length;i++) {
                const entry=read(list[i]);
                matrices.multiply(out,componentMatrix(entry));
                two=two && entry.is2D;
            }
            return matrices.create(out,two);
        }
    }
    iterable(CSSTransformValue);
    function scalarValue(value, unit) {
        const s=numeric(value);
        if (s.kind==="unit" && s.unit===unit) return s.value;
        return numeric(apply(numericTo,value,[unit])).value;
    }
    // CSS Transforms 1 and 2 #mathematical-description. Resolve only
    // components used by this dimension. Relative lengths lack a reference
    // box here, so converting one to px fails before any matrix is returned.
    function componentMatrix(s) {
        const two=s.is2D;
        if (s.name==="matrix") {
            const m=matrices.state(s.matrix,false).m;
            return two ? matrices.elements2D(m[0],m[1],m[4],m[5],m[12],m[13]) : m;
        }
        const m=matrices.elements2D(1,0,0,1,0,0);
        switch (s.name) {
        case "translate":
            m[12]=scalarValue(s.x,"px"); m[13]=scalarValue(s.y,"px");
            if (!two) m[14]=scalarValue(s.z,"px");
            break;
        case "scale":
            m[0]=scalarValue(s.x,"number"); m[5]=scalarValue(s.y,"number");
            if (!two) m[10]=scalarValue(s.z,"number");
            break;
        case "rotate":
            matrices.rotate(m,two ? 0 : scalarValue(s.x,"number"),
                two ? 0 : scalarValue(s.y,"number"),two ? 1 : scalarValue(s.z,"number"),
                scalarValue(s.angle,"deg"));
            break;
        case "perspective":
            if (read(s.length).type) m[11]=-1/max(1,scalarValue(s.length,"px"));
            break;
        default:
            // skew(ax, ay) is a single shear with two off-diagonal entries.
            if (s.ax) m[4]=tan(scalarValue(s.ax,"deg")*radians);
            if (s.ay) m[1]=tan(scalarValue(s.ay,"deg")*radians);
        }
        return m;
    }
    function componentText(s) {
        const n=v=>numberText(numeric(v));
        let name=s.name, body;
        switch (name) {
        case "matrix": return apply(matrices.text,s.matrix,[]);
        case "scale":
        case "translate":
            body=n(s.x);
            if (!s.is2D || name!=="scale" || !equal(s.x,s.y)) body+=", "+n(s.y);
            if (!s.is2D) {name+="3d";body+=", "+n(s.z);}
            break;
        case "rotate":
            body=n(s.angle);
            if (!s.is2D) {
                name+="3d";
                body=n(s.x)+", "+n(s.y)+", "+n(s.z)+","+body;
            }
            break;
        case "perspective": {
            const value=read(s.length);
            body=serialize(value);
            if (value.kind==="unit" && value.value<0) body="calc("+body+")";
            break;
        }
        case "skewX": body=n(s.ax);break;
        case "skewY": body=n(s.ay);break;
        default:
            body=n(s.ax);
            if (numeric(s.ay).kind!=="unit" || numeric(s.ay).value!==0) body+=", "+n(s.ay);
        }
        return name+"("+body+")";
    }
    function transformText(s) {
        return apply(join,each(s.items,v=>componentText(read(v))),[" "]);
    }

    // CSS Typed OM #reify-transformvalue, CSS Transforms 2
    // #transform-functions. Unitless zeroes take the production's unit.
    function reifyTransform(token) {
        if (!token || token[0]!=="f") syntax();
        const name=token[1], source=token[2], args=[];
        for (let i=0;i<source.length;i++) {
            const part=source[i];
            if (part!==" " && part!==",") push(args,part);
        }
        function arg(i,zero) {
            const t=args[i];
            if (zero && t && t[0]==="n" && t[1]===0 && t[2]==="number") return unitValue(0,zero);
            return numericLeaf(t,false);
        }
        function factor(i) {
            const v=arg(i);
            return pure(numeric(v).type,6) ? unitValue(scalarValue(v,"percent")/100,"number") : v;
        }
        const zero=()=>unitValue(0,"px");
        switch (name) {
        case "translate": return new CSSTranslate(arg(0,"px"),args.length===1 ? zero() : arg(1,"px"));
        case "translatex": return new CSSTranslate(arg(0,"px"),zero());
        case "translatey": return new CSSTranslate(zero(),arg(0,"px"));
        case "translatez": return new CSSTranslate(zero(),zero(),arg(0,"px"));
        case "translate3d": return new CSSTranslate(arg(0,"px"),arg(1,"px"),arg(2,"px"));
        case "scale": return new CSSScale(factor(0),factor(args.length===1 ? 0 : 1));
        case "scalex": return new CSSScale(factor(0),1);
        case "scaley": return new CSSScale(1,factor(0));
        case "scalez": return new CSSScale(1,1,factor(0));
        case "scale3d": return new CSSScale(factor(0),factor(1),factor(2));
        case "rotate": return new CSSRotate(arg(0,"deg"));
        case "rotatex": return new CSSRotate(1,0,0,arg(0,"deg"));
        case "rotatey": return new CSSRotate(0,1,0,arg(0,"deg"));
        case "rotatez": return new CSSRotate(0,0,1,arg(0,"deg"));
        case "rotate3d": return new CSSRotate(arg(0),arg(1),arg(2),arg(3,"deg"));
        case "skew": return new CSSSkew(arg(0,"deg"),args.length===1 ? unitValue(0,"deg") : arg(1,"deg"));
        case "skewx": return new CSSSkewX(arg(0,"deg"));
        case "skewy": return new CSSSkewY(arg(0,"deg"));
        case "perspective": return new CSSPerspective(args[0]?.[0]==="i" ? args[0][1] : arg(0,"px"));
        case "matrix":
        case "matrix3d": {
            const two=name==="matrix";
            if (args.length!==(two ? 6 : 16)) syntax();
            const v=each(args,token=>scalarValue(numericLeaf(token,false),"number"));
            const m=two ? matrices.elements2D(v[0],v[1],v[2],v[3],v[4],v[5]) : v;
            return new CSSMatrixComponent(matrices.create(m,two));
        }
        default: syntax();
        }
    }
    class CSSImageValue extends CSSStyleValue {
        constructor() { super(arguments[0]===token ? token : null); }
    }
    function unparsed(segments) {
        const items=each(segments,part=>typeof part==="string" ? part :
            new CSSVariableReferenceValue(part[0],part[1]===null ? null : unparsed(part[1])));
        return new CSSUnparsedValue(items);
    }
    function direct(name,text) {
        return write(new CSSStyleValue(token),
            {__proto__:null,kind:"direct",style:true,property:name,value:text});
    }
    function imageValue(text) {
        return write(new CSSImageValue(token),{__proto__:null,kind:"image",style:true,value:text});
    }
    function propertyName(input) {
        const name=usv(input);
        return name[0]==="-" && name[1]==="-" ? name : asciiLower(name);
    }
    function wideKeyword(word) {
        return word==="inherit" || word==="initial" || word==="unset" ||
            word==="revert" || word==="revert-layer";
    }
    // Single-value grammar arms which assign a bare zero a length unit.
    const lengthZero= /^(?:(?:min-|max-)?(?:width|height|inline-size|block-size)|(?:margin|padding|inset)(?:-.+)?|(?:top|bottom|left|right)|border-(?:(?:(?:top|bottom|right|left|(?:block|inline)(?:-(?:start|end))?)-)?width|(?:(?:top|bottom)-(?:left|right)|(?:start|end)-(?:start|end))-radius)|outline-width|outline-offset|column-width|column-rule-width|(?:column|row)-gap|flex-basis|font-size|letter-spacing|word-spacing|perspective|text-indent|text-underline-offset|vertical-align|scroll-(?:margin|padding)-.+|(?:cx|cy|x|y|r|rx|ry))$/;
    const colorProperty=/(?:^|-)color$/;
    const testRE=RegExp.prototype.test;
    function reify(name,text,shorthand) {
        if (typeof text!=="string") return unparsed(text);
        const input=api.tokens(text), first=input?.[0];
        if (!first) return direct(name,text);
        const ident=first[0]==="i" ? asciiLower(first[1]) : null;
        if (ident && input.length===1 && wideKeyword(ident)) return new CSSKeywordValue(ident);
        if (shorthand || name==="font-family") return direct(name,text);
        if (apply(testRE,colorProperty,[name]))
            return ident==="currentcolor" && name!=="background-color" ?
                new CSSKeywordValue(ident) : direct(name,text);
        if (ident && input.length===1) {
            if (name==="animation-name" && ident!=="none" ||
                name==="font-palette" && first[1][0]==="-") return direct(name,text);
            return new CSSKeywordValue(name[0]==="-" && name[1]==="-" ? first[1] : ident);
        }
        if (ident && input.length===3 && input[1]===" " && input[2]?.[0]==="i") {
            const last=asciiLower(input[2][1]);
            if (name==="background-repeat" || name==="mask-repeat") {
                if (ident===last) return new CSSKeywordValue(ident);
                if (ident==="repeat" && last==="no-repeat") return new CSSKeywordValue("repeat-x");
                if (ident==="no-repeat" && last==="repeat") return new CSSKeywordValue("repeat-y");
            }
            if ((name==="align-items" || name==="align-self" || name==="justify-self" || name==="justify-items")
                && ident==="first" && last==="baseline") return new CSSKeywordValue("baseline");
        }
        if (name==="background-image" || name==="mask-image" || name==="list-style-image" ||
            name[0]==="-" && name[1]==="-" && (first[0]==="u" || first[1]==="url"))
            return imageValue(text);
        if (name==="transform" || name[0]==="-" && name[1]==="-" && first[0]==="f") {
            const parts=[];
            try {
                for (let i=0;i<input.length;i++) if (input[i]!==" ") push(parts,reifyTransform(input[i]));
                return new CSSTransformValue(parts);
            } catch (_) {
                // A valid expression may have no corresponding typed object.
            }
        }
        if (input.length===1 && (first[0]==="n" || first[0]==="f")) {
            if (first[0]==="n" && first[1]===0 && first[2]==="number" && apply(testRE,lengthZero,[name]))
                return unitValue(0,"px");
            try { return numericLeaf(first,false); } catch (_) {}
        }
        return direct(name,text);
    }

    // Typed OM #the-stylepropertymap. Store a live source with each map.
    // Values handed to callers are independent snapshots. A borrowed
    // method reads the original source even if invoked in another realm.
    function checkedName(name) {
        const names=api.native("names",name);
        if (!names.length) invalid("Unsupported CSS property");
        return names;
    }
    function decodeParts(name,wire,shorthand,original) {
        if (!wire) return [];
        return each(wire[1],entry=>{
            const object=wire[2]==="direct" ? direct(name,entry) :
                wire[2]==="image" ? imageValue(entry) : reify(name,entry,shorthand);
            return original ? parsed(object,typeof entry==="string" ? entry : original) : object;
        });
    }
    function parseStyle(property,cssText,all) {
        const name=propertyName(property), text=usv(cssText);
        const shorthand=checkedName(name).length>1;
        const wire=api.native("typed-parse",name,text);
        if (!wire) invalid();
        const result=decodeParts(name,wire,shorthand,text);
        return all ? result : result[0];
    }
    if (api.native) {
        operation(CSSStyleValue,"parse",{parse(property,cssText) {
            required(arguments.length,2);
            return parseStyle(property,cssText,false);
        }}.parse);
        operation(CSSStyleValue,"parseAll",{parseAll(property,cssText) {
            required(arguments.length,2);
            return parseStyle(property,cssText,true);
        }}.parseAll);
    }
    function styleMap(v,writable=false) {
        const s=need(v,"map");
        if (writable && s.computed) invalid("Read-only StylePropertyMap");
        return s;
    }
    function propertyParts(s,name) {
        const source=s.source;
        if (s.computed) {
            source.flush();
            return source.native("typed-computed",s.id,name);
        }
        const text=source.declared(s.declaration,name);
        return text===null ? null : source.native("typed-read",name,text);
    }
    function mapRead(s,property,mode) {
        const name=propertyName(property);
        const names=checkedName(name);
        const wire=propertyParts(s,name);
        if (mode==="has") return !!wire;
        const values=decodeParts(name,wire,names.length>1,false);
        return mode==="get" ? values[0] : values;
    }
    const codePointAt=String.prototype.codePointAt;
    function propertyOrder(a,b) {
        // Standard names first, then vendor-prefixed, then custom names.
        const group=s=>s[0]!=="-" ? 0 : s[1]!=="-" ? 1 : 2;
        const first=group(a),second=group(b);
        if (first!==second) return first-second;
        if (first!==2) return a<b ? -1 : a>b ? 1 : 0;
        let i=0;
        while (i<a.length && i<b.length) {
            const x=apply(codePointAt,a,[i]),y=apply(codePointAt,b,[i]);
            if (x!==y) return x-y;
            i+=x>65535 ? 2 : 1;
        }
        return a.length-b.length;
    }
    function mapKeys(s,iteratorState) {
        if (!s.computed) return s.source.declared(s.declaration,null);
        s.source.flush();
        const epoch=s.source.epoch();
        if (iteratorState && iteratorState.epoch===epoch && iteratorState.keys) return iteratorState.keys;
        const keys=s.source.native("typed-names",s.id) || [];
        apply(sort,keys,[propertyOrder]);
        // The iterator alone retains this snapshot, and only until the
        // next mutation. Avoid serializing all supported names per item.
        if (iteratorState) { iteratorState.keys=keys; iteratorState.epoch=epoch; }
        return keys;
    }
    const prototypeOf=Object.getPrototypeOf;
    const iteratorPrototype=create(prototypeOf(prototypeOf([][iterator]())));
    define(iteratorPrototype,tag,{__proto__:null,value:"StylePropertyMapReadOnly Iterator",configurable:true});
    function mapIterator(target,mode) {
        return write(create(iteratorPrototype),
            {__proto__:null,kind:"style-iterator",target:styleMap(target),mode,index:0});
    }
    operation(iteratorPrototype,"next",{next() {
        const it=need(this,"style-iterator");
        const names=mapKeys(it.target,it);
        if (it.index>=names.length) return {done:true,value:undefined};
        const key=names[it.index++];
        if (it.mode==="key") return {done:false,value:key};
        const values=decodeParts(key,propertyParts(it.target,key),false,false);
        return {done:false,value:it.mode==="value" ? values : [key,values]};
    }}.next);
    class StylePropertyMapReadOnly {
        constructor() { invalid("Illegal constructor"); }
        get size() { return mapKeys(styleMap(this)).length; }
        get(property) { required(arguments.length);return mapRead(styleMap(this),property,"get"); }
        getAll(property) { required(arguments.length);return mapRead(styleMap(this),property,"all"); }
        has(property) { required(arguments.length);return mapRead(styleMap(this),property,"has"); }
        keys() { return mapIterator(this,"key"); }
        values() { return mapIterator(this,"value"); }
        entries() { return mapIterator(this,"pair"); }
        forEach(callback,thisArg=undefined) {
            const s=styleMap(this), state=create(null);
            if (typeof callback!=="function") invalid("Expected a callback");
            for (let i=0;;i++) {
                const names=mapKeys(s,state);
                if (i>=names.length) return;
                const name=names[i];
                apply(callback,thisArg,[decodeParts(name,propertyParts(s,name),false,false),name,this]);
            }
        }
    }
    define(StylePropertyMapReadOnly.prototype,iterator,{__proto__:null,configurable:true,writable:true,
        value:StylePropertyMapReadOnly.prototype.entries});

    function changeProperty(receiver,property,values,append) {
        const s=styleMap(receiver,true), name=propertyName(property);
        const args=each(values,v=>read(v)?.style ? v : usv(v));
        checkedName(name);
        const sep=api.native("typed-separator",name);
        const combine=append || args.length>1;
        if (!sep && combine) invalid("Expected a list-valued CSS property");
        if (!args.length) {
            if (append) return;
            invalid("Missing CSS value");
        }
        const text=[];
        if (append) {
            const old=s.source.declared(s.declaration,name);
            if (old!==null) {
                const wire=api.native("typed-read",name,old);
                if (!wire || typeof wire[1][0]!=="string" || wideKeyword(asciiLower(apply(trim,old,[]))))
                    invalid("Cannot append to a pending substitution or CSS-wide keyword");
                push(text,old);
            }
        }
        for (let i=0;i<args.length;i++) {
            const v=args[i], data=read(v);
            if (data?.property!==undefined && data.property!==name) invalid("Value belongs to a different property");
            if (combine && data?.kind==="unparsed") invalid("Unparsed values can only be set alone");
            let value;
            if (!data) value=v;
            else if (data.kind==="keyword") value=api.native("identifier",data.value);
            else {
                if (data.type && pure(data.type,-1) && apply(testRE,lengthZero,[name]))
                    invalid("A unitless number is not a length");
                value=serialize(data);
            }
            // Validate each input before joining. An out-of-range typed
            // number is wrapped as a math value per #create-an-internal-representation.
            let valid=api.native("typed-parse",name,value);
            if (!valid && data?.kind==="unit") {
                value="calc("+value+")";
                valid=api.native("typed-parse",name,value);
            }
            if (!valid || combine && (typeof valid[1][0]!=="string" ||
                wideKeyword(asciiLower(apply(trim,value,[]))))) invalid();
            push(text,value);
        }
        if (!s.source.edit(s.declaration,name,apply(join,text,[sep]),append))
            invalid("CSS value does not match property grammar");
    }
    class StylePropertyMap extends StylePropertyMapReadOnly {
        set(property,...values) {
            required(arguments.length);
            changeProperty(this,property,values,false);
        }
        append(property,...values) {
            required(arguments.length);
            changeProperty(this,property,values,true);
        }
        delete(property) {
            const s=styleMap(this,true);
            required(arguments.length);
            const name=propertyName(property);
            checkedName(name);
            s.source.edit(s.declaration,name,null);
        }
        clear() {
            const s=styleMap(this,true);
            s.source.edit(s.declaration,null,null);
        }
    }

    // Install constructor objects and CSS.<unit>() methods in this Realm.
    const interfaces=[CSSStyleValue,CSSKeywordValue,CSSVariableReferenceValue,CSSUnparsedValue,
        CSSNumericValue,CSSNumericArray,CSSUnitValue,CSSMathValue,CSSMathSum,CSSMathProduct,
        CSSMathNegate,CSSMathInvert,CSSMathMin,CSSMathMax,CSSMathClamp,
        CSSColorValue,CSSRGB,CSSHSL,CSSHWB,CSSLab,CSSLCH,CSSOKLab,CSSOKLCH,CSSColor,
        CSSTransformValue,CSSTransformComponent,CSSTranslate,CSSScale,CSSRotate,CSSSkew,
        CSSSkewX,CSSSkewY,CSSPerspective,CSSMatrixComponent,CSSImageValue,StylePropertyMapReadOnly];
    if (api.native) push(interfaces,StylePropertyMap);
    for (let i=0;i<interfaces.length;i++) expose(interfaces[i]);
    const css=api.css || {};
    if (!api.css) define(g,"CSS",{__proto__:null,value:css,writable:true,configurable:true});
    if (!descriptor(css,tag)) define(css,tag,{__proto__:null,value:"CSS",configurable:true});
    for (let i=0;i<factories.length;i++) {
        const key=factories[i], name=asciiLower(key);
        operation(css,key,{[key](value) {
            required(arguments.length);
            return unitValue(number(value),name);
        }}[key]);
    }
    if (api.native) return {
        __proto__:null,
        computed(element,id) {
            return write(create(StylePropertyMapReadOnly.prototype),
                {__proto__:null,kind:"map",source:api,computed:true,element,id:str(id)});
        },
        declared(declaration) {
            return write(create(StylePropertyMap.prototype),
                {__proto__:null,kind:"map",source:api,computed:false,declaration});
        }
    };
}
