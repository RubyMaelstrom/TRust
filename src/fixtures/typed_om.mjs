// CSS Typed OM Level 1. Exercise public APIs through the page and worker
// bootstraps. The script runs in the interpreter, bytecode and JIT tiers.
(() => {
    "use strict";
    const worker = typeof document === "undefined";
    function check(pass, label) {
        if (!pass) throw new Error(label);
    }
    function throws(name, operation) {
        try { operation(); } catch (e) {
            if (e.name === name) return;
            throw e;
        }
        throw new Error("Expected " + name);
    }

    check(typeof globalThis.installTypedOM === "undefined", "private bootstrap");
    throws("TypeError", () => new CSSStyleValue());
    throws("TypeError", () => new CSSMathValue());
    throws("TypeError", () => new CSSNumericArray());
    throws("TypeError", () => CSS.px(Infinity));
    throws("TypeError", () => CSS.px(1).add(CSS.s(1)));
    throws("TypeError", () => CSSNumericValue.prototype.to.call({},"px"));
    throws("TypeError", () => CSSStyleValue.prototype.toString.call({value:"none"}));
    const px=CSS.in(1).to("px");
    check(px.value === 96 && px instanceof CSSUnitValue && px instanceof CSSStyleValue,
        "canonical absolute unit");
    check(CSS.px(4).div(CSS.px(2)).to("number").value === 2, "cancel dimensions");
    check(CSS.px(1).add(CSS.percent(2)).type().percentHint === "length", "percentage hint");
    check(new CSSMathClamp(CSS.deg(0),CSS.turn(2),CSS.deg(90)).to("deg").value === 90, "clamp");
    check(String(new CSSMathSum(1,new CSSMathNegate(2),3)) === "calc(1 - 2 + 3)", "sum");
    const x=new CSSMathMax(CSS.px(3),px);
    check(x.values === x.values && x.values[1] === px && x.values.length === 2, "numeric array");
    check(!Reflect.set(x.values,"0",px), "read-only indices");
    let a=CSS.s(2), b=CSS.s(2);
    for (let i=0;i<64;i++) {
        a=new CSSMathMin(a,a);
        b=new CSSMathMin(b,b);
    }
    check(a.equals(b), "shared subtrees");
    const ref=new CSSVariableReferenceValue("--x",new CSSUnparsedValue(["15px"]));
    const text=new CSSUnparsedValue(["calc(",ref,")"]);
    ref.variable="--y";
    check(String(text) === "calc(var(--y, 15px))", "live variable fallback");
    const color=new CSSColor("display-p3",[1,.6,.2],.5);
    const channels=color.channels;
    color.channels=[1,"none",.3];
    throws("SyntaxError", () => Object.defineProperty(channels,1,{value:CSS.deg(9)}));
    check(channels === color.channels && String(channels[1]) === "none", "channel identity");
    // CSS Typed OM #transformvalue-objects. Conversion post-multiplies
    // the component matrices in list order, independently of page hooks.
    const translate=new CSSTranslate(CSS.in(1),CSS.px(12),CSS.em(3));
    throws("TypeError", () => translate.toMatrix());
    translate.is2D=true;
    const scale=new CSSScale(2,2), transforms=new CSSTransformValue([translate,scale]);
    const matrix=transforms.toMatrix();
    check(transforms.is2D && matrix.is2D && matrix.a===2 && matrix.e===96 && matrix.f===12,
        "2D projection and product order");
    check(String(transforms)==="translate(1in, 12px) scale(2)", "component serialization");
    throws("TypeError",()=>translate.z=CSS.percent(2));
    throws("TypeError",()=>new CSSTranslate(CSS.percent(20),CSS.px(0)).toMatrix());
    throws("TypeError",()=>new CSSTransformValue([]));
    throws("RangeError",()=>transforms[4]=scale);
    throws("TypeError",()=>transforms[0]=CSS.px(1));
    const rotation=new CSSRotate(0,0,1,CSS.deg(90));
    transforms[2]=rotation;
    check(!transforms.is2D && transforms.toMatrix().b===2, "mutable transform list");
    check(String(rotation)==="rotate3d(0, 0, 1,90deg)", "CSSRotate step 7 separator");
    const component=new CSSMatrixComponent(matrix);
    component.matrix.e=21;
    const copy=component.toMatrix();
    copy.e=17;
    check(matrix.e===21 && component.toMatrix().e===21, "matrix identity and snapshot");
    check(new CSSPerspective(CSS.px(0)).toMatrix().m34===-1, "perspective minimum");
    check(String(new CSSPerspective(CSS.px(-1)))==="perspective(calc(-1px))", "negative length");
    check(new CSSPerspective("none").toMatrix().isIdentity, "no perspective");
    check(typeof globalThis.__typedMatrixOps==="undefined", "private matrix operations");
    const canvas=worker ? new OffscreenCanvas(5,5) : document.createElement("canvas");
    const ctx=canvas.getContext("2d");
    ctx.fillStyle=new CSSRGB(1,0,0);
    ctx.fillRect(0,0,3,3);
    check(ctx.getImageData(1,1,1,1).data.join() === "255,0,0,255", "canvas pixels");
    if (worker) {
        check(!("parse" in CSSNumericValue) && !("parse" in CSSColorValue), "Window-only parsers");
        return "worker-ok";
    }

    const saved=JSON.parse;
    JSON.parse=()=>{ throw new Error("page parser"); };
    try {
        const n=CSSNumericValue.parse("/**/2e-2\\70x");
        check(n.unit==="px" && n.value===.02, "CSS escapes and exponents");
        check(CSSNumericValue.parse("calc(1in + 2px)").to("px").value===98, "parse quantity");
        throws("SyntaxError",()=>CSSNumericValue.parse("calc(10px+2px)"));
        throws("SyntaxError",()=>CSSNumericValue.parse("calc(2px + 1s)"));
        const blue=CSSColorValue.parse("#00f8");
        check(blue instanceof CSSRGB && blue.b.value===255, "hex");
        check(CSSColorValue.parse("currentColor").value==="currentcolor", "keyword");
        throws("SyntaxError",()=>CSSColorValue.parse("#nope"));
    } finally { JSON.parse=saved; }
    // #the-stylepropertymap and #reify-tokens. Read back through a
    // separate API after writes, deletes and a rejected mixed-value edit.
    const article=document.createElement("article");
    document.body.append(article);
    const map=article.attributeStyleMap, computed=article.computedStyleMap();
    check(map instanceof StylePropertyMap && map===article.attributeStyleMap, "inline identity");
    check(computed instanceof StylePropertyMapReadOnly && !(computed instanceof StylePropertyMap) &&
        computed===article.computedStyleMap(), "computed identity");
    check(map.size===0 && map.get("width")===undefined && !map.has("width"), "empty map");
    throws("TypeError",()=>map.set("not-a-property","abc"));
    throws("TypeError",()=>new StylePropertyMap());
    throws("TypeError",()=>StylePropertyMap.prototype.set.call(computed,"display","none"));
    throws("TypeError",()=>map.set("width", CSS.deg(30)));
    map.set("WiDtH",CSS.percent(50));
    check(article.style.width==="50%" && computed.get("width").unit==="percent", "computed percentage");
    const before=map.get("width");
    before.value=99;
    check(map.get("width").value===50, "read snapshots");
    // An invisible border has a nonzero computed width and zero used
    // width. Read both interfaces again after changing only the style.
    map.set("border-inline-start-width", "thick");
    check(computed.get("border-left-width").value===5 &&
        computed.get("border-inline-start-width").value===5 &&
        getComputedStyle(article).borderLeftWidth==="0px","computed border without a style");
    map.set("border-left-style","solid");
    check(getComputedStyle(article).borderLeftWidth==="5px","visible border");
    map.set("border-left-style","hidden");
    check(computed.get("border-left-width").value===5 &&
        getComputedStyle(article).borderLeftWidth==="0px","hidden border");
    throws("TypeError",()=>map.set("border-left-width", CSS.percent(0)));
    check(computed.get("border-left-width").value===5,"invalid unit is atomic");
    map.set("border-left-width",CSS.em(-2));
    check(map.get("border-left-width") instanceof CSSMathSum &&
        computed.get("border-left-width").value===0,"negative width becomes a clamped calculation");
    map.set("border-start-end-radius", CSS.percent(20));
    check(map.get("border-start-end-radius").value===20 &&
        computed.get("border-top-right-radius").constructor===CSSStyleValue &&
        String(computed.get("border-start-end-radius"))==="20%","computed radius pair");
    map.set("writing-mode","vertical-rl");
    check(getComputedStyle(article).borderBottomRightRadius==="20%","vertical corner");
    map.set("direction","rtl");
    check(getComputedStyle(article).borderTopRightRadius==="20%" &&
        [...computed.keys()].includes("border-start-end-radius"),"logical corner enumeration");
    for(const key of ["border","writing-mode","direction","border-start-end-radius"])
        map.delete(key);
    // SVG 2 geometry properties participate in CSS without mutating
    // the corresponding presentation attributes.
    const graphic = document.createElementNS("http://www.w3.org/2000/svg", "svg");
    graphic.setAttribute("width","150");
    graphic.setAttribute("height","100");
    graphic.innerHTML='<circle cx="12" cy="40" r="9"/>';
    document.body.appendChild(graphic);
    const dot=graphic.firstElementChild, liveGeometry=dot.computedStyleMap();
    dot.attributeStyleMap.set("cx", CSS.percent(40));
    dot.attributeStyleMap.set("r", CSS.px(15));
    check(liveGeometry.get("cx").unit==="percent" && liveGeometry.get("r").value===15 &&
        dot.getBBox().x===45 && dot.cx.baseVal.value===12,"SVG CSS and attribute values");
    dot.attributeStyleMap.set("r", CSS.percent(-3));
    check(dot.attributeStyleMap.get("r") instanceof CSSMathSum &&
        liveGeometry.get("r").value===0 && dot.getBBox().width===0, "SVG radius range");
    dot.attributeStyleMap.delete("r");
    check(dot.getBBox().width===18 && dot.getAttribute("r")==="9","SVG hint restored");
    throws("TypeError",()=>dot.attributeStyleMap.set("x", CSS.number(0)));
    throws("TypeError",()=>dot.attributeStyleMap.set("r", "auto"));
    graphic.remove();
    article.style.lineHeight="1.5";
    check(computed.get("line-height").unit==="number", "computed line height");
    map.set("transition-duration",CSS.s(1),"2s");
    map.append("transition-duration",CSS.ms(250));
    throws("TypeError",()=>map.append("transition-duration","3s","4px"));
    check(map.getAll("transition-duration").map(String).join("|")==="1s|2s|250ms", "atomic list edit");
    map.set("--Case","var(--A, var(--B,))");
    const custom=map.get("--Case");
    check(custom instanceof CSSUnparsedValue && custom[0].variable==="--A" &&
        custom[0].fallback[1].variable==="--B" && custom[0].fallback[1].fallback.length===0,
        "empty and nested fallback");
    check(!map.has("--case"), "case sensitive");
    const parsed=CSSStyleValue.parse("transform","translateX(12px) scale(2)");
    check(parsed instanceof CSSTransformValue && parsed[0].y.value===0 &&
        parsed.toMatrix().e===12 && parsed.toMatrix().a===2, "parse transforms");
    map.set("transform",parsed);
    check(computed.get("transform")[0] instanceof CSSTranslate, "computed transform list");
    const border=CSSStyleValue.parse("margin","1px 2px");
    map.set("margin",border);
    throws("TypeError",()=>map.set("padding",border));
    check(map.get("margin-left").value===2, "shorthand expansion");
    map.delete("margin");
    check(!map.has("margin-left"), "shorthand deletion");
    map.clear();
    article.style.cssText="height:10px; width:5px";
    const steps=map.keys();
    check(steps.next().value==="height","first key");
    map.set("width","20px");
    map.set("position","fixed");
    check([...steps].join()==="width,position", "live iteration");
    const sheet=document.createElement("style");
    sheet.textContent="article { opacity: .5 }";
    document.head.append(sheet);
    const rule=sheet.sheet.cssRules[0], declared=rule.styleMap;
    check(declared===rule.styleMap && declared.get("opacity").value===.5, "rule identity");
    declared.set("opacity",CSS.number(.75));
    check(computed.get("opacity").value===.75, "live rule mutation");
    sheet.remove();
    map.clear();
    article.remove();

    const frame=document.createElement("iframe");
    document.body.append(frame);
    __trust.hydrateFrames();
    const child=frame.contentWindow, other=child.CSS.px(8);
    const inner=frame.contentDocument.createElement("span");
    inner.attributeStyleMap.set("width",px);
    check(StylePropertyMapReadOnly.prototype.get.call(inner.attributeStyleMap,"width").value===96, "shared map slots");
    check(other instanceof child.CSSUnitValue && !(other instanceof CSSUnitValue), "realms");
    check(px.add(other).to("px").value === 104, "cross-realm operands");
    frame.remove();
    check(CSSUnitValue.prototype.to.call(other, "px").value===8, "live retained values");
    return "window-ok";
})()
