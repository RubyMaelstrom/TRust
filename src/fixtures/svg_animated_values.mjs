// SVG 2 types.html#ReflectingDOM, #InterfaceSVGLength, #InterfaceSVGAngle,
// #ListInterfaces and the SVGAnimated* interfaces; coords.html
// #InterfaceSVGPreserveAspectRatio; shapes.html#InterfaceSVGPointList;
// Filter Effects 1 and CSS Masking 1 DOM interfaces.
(() => {
    const check = (condition, message) => { if (!condition) throw new Error(message); };
    const thrown = (f) => { try { f(); return 'none'; } catch (e) { return e.name; } };
    const NS = 'http://www.w3.org/2000/svg', XLINK = 'http://www.w3.org/1999/xlink';
    const make = (name, parent) => { const e = document.createElementNS(NS, name); if (parent) parent.append(e); return e; };
    const svg = make('svg', document.body);
    svg.setAttribute('width', '200'); svg.setAttribute('height', '100');
    const rect = make('rect', svg);

    // Interfaces by case-sensitive local name.
    check(rect instanceof SVGRectElement && make('feGaussianBlur') instanceof SVGFEGaussianBlurElement, 'element interfaces');
    check(make('feFuncR') instanceof SVGComponentTransferFunctionElement && make('symbol') instanceof SVGGraphicsElement, 'base interfaces');
    check(!(make('RECT') instanceof SVGRectElement) && make('RECT') instanceof SVGElement, 'local names are case-sensitive');
    check(make('metadata') instanceof SVGMetadataElement && make('clipPath') instanceof SVGClipPathElement, 'more interfaces');
    check(make('animate') instanceof SVGAnimateElement && make('set') instanceof SVGSetElement &&
        make('animateMotion') instanceof SVGAnimationElement && make('animateTransform') instanceof SVGAnimationElement &&
        make('mpath') instanceof SVGMPathElement, 'SVG animation interfaces');
    check(thrown(() => Object.getOwnPropertyDescriptor(SVGRectElement.prototype, 'x').get.call(make('circle'))) === 'TypeError', 'brand check');
    check(thrown(() => new SVGLength()) === 'TypeError' && thrown(() => new SVGAnimatedLength()) === 'TypeError', 'no constructors');

    // SVGAnimatedLength and SVGLength.
    const x = rect.x;
    check(x instanceof SVGAnimatedLength && rect.x === x && x.baseVal === x.baseVal && x.baseVal !== x.animVal, '[SameObject]');
    check(x.baseVal.value === 0 && x.baseVal.unitType === SVGLength.SVG_LENGTHTYPE_NUMBER && x.baseVal.valueAsString === '0', 'initial length');
    rect.setAttribute('x', '10%');
    check(x.baseVal.unitType === 2 && x.baseVal.valueInSpecifiedUnits === 10 && x.baseVal.valueAsString === '10%', 'percentage');
    check(x.baseVal.value === 20 && x.animVal.value === 20, 'horizontal percentage ' + x.baseVal.value);
    rect.setAttribute('y', '50%');
    check(rect.y.baseVal.value === 50, 'vertical percentage ' + rect.y.baseVal.value);
    const circle = make('circle', svg);
    circle.setAttribute('r', '10%');
    check(Math.abs(circle.r.baseVal.value - Math.sqrt((200 * 200 + 100 * 100) / 2) / 10) < 1e-3, 'diagonal percentage ' + circle.r.baseVal.value);
    x.baseVal.value = 5;
    check(rect.getAttribute('x') === '2.5%' && x.baseVal.unitType === SVGLength.SVG_LENGTHTYPE_PERCENTAGE &&
        x.baseVal.value === 5, 'value setter retains percentage ' + rect.getAttribute('x'));
    x.baseVal.newValueSpecifiedUnits(SVGLength.SVG_LENGTHTYPE_CM, 2.54);
    check(rect.getAttribute('x') === '2.54cm' && Math.abs(x.baseVal.value - 96) < 1e-3, 'newValueSpecifiedUnits ' + rect.getAttribute('x'));
    x.baseVal.convertToSpecifiedUnits(SVGLength.SVG_LENGTHTYPE_MM);
    check(rect.getAttribute('x') === '25.4mm', 'convertToSpecifiedUnits ' + rect.getAttribute('x'));
    x.baseVal.valueAsString = '3in';
    check(x.baseVal.value === 288 && x.baseVal.unitType === SVGLength.SVG_LENGTHTYPE_IN, 'valueAsString');
    check(thrown(() => { x.baseVal.valueAsString = 'bogus'; }) === 'SyntaxError', 'invalid valueAsString');
    check(thrown(() => x.baseVal.newValueSpecifiedUnits(0, 1)) === 'NotSupportedError', 'unknown unit type');
    check(thrown(() => { x.animVal.value = 1; }) === 'NoModificationAllowedError', 'animVal is read only');
    rect.setAttribute('x', '2em');
    rect.style.fontSize = '20px';
    check(x.baseVal.value === 40, 'em ' + x.baseVal.value);
    rect.setAttribute('width', 'oops');
    check(rect.width.baseVal.value === 0 && rect.width.baseVal.unitType === 1, 'invalid attribute is the initial value');
    rect.setAttribute('x', '1vw');
    check(x.baseVal.unitType === 0 && x.baseVal.valueAsString === '1vw', 'other CSS units are unknown');
    const detached = svg.createSVGLength();
    detached.valueAsString = '50%';
    check(detached.value === 50, 'detached percentage basis is 100');
    detached.value = 23;
    check(detached.valueAsString === '23%', 'detached percentage setter');
    detached.valueAsString = '1in';
    detached.value = 48;
    check(detached.valueAsString === '0.5in' && detached.unitType === 8, 'absolute setter keeps inches');
    detached.valueAsString = '1em';
    detached.value = 32;
    check(detached.valueAsString === '2em', 'detached em basis');
    detached.valueAsString = 'calc(30% + 1em)';
    check(detached.unitType === 0 && detached.value === 46 &&
        detached.valueInSpecifiedUnits === 0, 'detached scalar conversion ' + detached.valueAsString);
    detached.valueInSpecifiedUnits = -7;
    check(detached.valueAsString === '-7' && detached.unitType === 1, 'non-scalar becomes user units');
    check(thrown(() => { detached.valueAsString='4constructor'; }) === 'SyntaxError', 'no inherited unit');
    rect.rx.baseVal.value=-20;
    check(rect.getAttribute('rx')==='-20' && rect.rx.baseVal.value===0 && rect.rx.animVal.value===0,
        'invalid dimension writes remain visible in markup');
    rect.ry.baseVal.valueAsString='-9px';
    check(rect.getAttribute('ry')==='-9px' && rect.ry.baseVal.valueAsString==='0','out-of-range string');
    circle.setAttribute('r','-10%');
    check(circle.r.baseVal.value===0 && circle.r.baseVal.unitType===1,'negative percentage radius');
    rect.x.baseVal.valueAsString='-2em';
    rect.x.baseVal.value=-10;
    check(rect.getAttribute('x')==='-0.5em','negative offset preserves em');
    rect.x.baseVal.valueAsString='calc(50% + 1em)';
    check(rect.x.baseVal.value===120 && rect.x.baseVal.unitType===0 && rect.x.baseVal.valueInSpecifiedUnits===0,
        'mixed calculation ' + rect.x.baseVal.valueAsString);
    rect.setAttribute('x','5\\70 x/**/');
    check(rect.x.baseVal.value===5 && rect.x.baseVal.valueAsString==='5px','escaped CSS unit');
    const ref=document.createElement('div');
    ref.style.fontSize='20px';
    document.body.appendChild(ref);
    for (const unit of ['ex','ch','cap','lh','rem','rch','ic','dvw','vb']) {
        ref.style.marginLeft='10'+unit;
        rect.x.baseVal.valueAsString='10'+unit;
        const want=parseFloat(getComputedStyle(ref).marginLeft);
        check(Math.abs(rect.x.baseVal.value-want)<.01,unit+' length '+rect.x.baseVal.value+' versus '+want);
    }
    ref.remove();
    rect.x.baseVal.valueAsString='2ch';
    rect.x.baseVal.value=18;
    check(rect.x.baseVal.unitType===1 && rect.getAttribute("x")==="18", 'unknown unit becomes a number');
    rect.x.baseVal.valueAsString='2ch';
    rect.x.baseVal.valueInSpecifiedUnits=4;
    check(rect.getAttribute("x")==="4ch", 'specified factor preserves unknown scalar unit');
    rect.x.baseVal.valueAsString='2ex';
    const ex = rect.x.baseVal.value;
    rect.x.baseVal.value=ex*3;
    check(Math.abs(rect.x.baseVal.valueInSpecifiedUnits-6)<.001, 'ex round trip');

    // viewBox: SVGAnimatedRect's DOMRects reflect and reserialize.
    svg.setAttribute('viewBox', '0 0 400 200');
    const viewBox = svg.viewBox.baseVal;
    check(viewBox instanceof DOMRect && viewBox.width === 400 && svg.viewBox.baseVal === viewBox, 'viewBox');
    rect.setAttribute('x', '10%');
    check(x.baseVal.value === 40, 'percentage of the viewBox user space ' + x.baseVal.value);
    viewBox.width = 800;
    check(svg.getAttribute('viewBox') === '0 0 800 200', 'viewBox reserialized ' + svg.getAttribute('viewBox'));
    svg.setAttribute('viewBox', '1 2 3 4');
    check(viewBox.x === 1 && viewBox.height === 4 && svg.viewBox.animVal.y === 2, 'viewBox is live');
    check(thrown(() => { svg.viewBox.animVal.x = 5; }) === 'NoModificationAllowedError' && viewBox.x === 1, 'viewBox animVal is read only');
    svg.removeAttribute('viewBox');
    check(viewBox.width === 0, 'removed viewBox');

    // SVGAnimatedPreserveAspectRatio.
    const par = svg.preserveAspectRatio;
    check(par.baseVal.align === SVGPreserveAspectRatio.SVG_PRESERVEASPECTRATIO_XMIDYMID && par.baseVal.meetOrSlice === 1, 'initial par');
    par.baseVal.align = SVGPreserveAspectRatio.SVG_PRESERVEASPECTRATIO_NONE;
    check(svg.getAttribute('preserveAspectRatio') === 'none meet', 'align setter ' + svg.getAttribute('preserveAspectRatio'));
    svg.setAttribute('preserveAspectRatio', 'xMinYMax slice');
    check(par.baseVal.align === 8 && par.animVal.meetOrSlice === 2, 'par reflects');
    check(thrown(() => { par.baseVal.align = 0; }) === 'TypeError' && thrown(() => { par.animVal.align = 1; }) === 'NoModificationAllowedError', 'par errors');

    // Numbers, integers, booleans, enumerations and strings.
    const stop = make('stop'); stop.setAttribute('offset', '50%');
    check(stop.offset.baseVal === 0.5, 'stop offset percentage');
    const path = make('path'); path.pathLength.baseVal = 10;
    check(path.getAttribute('pathLength') === '10' && path.pathLength.animVal === 10, 'pathLength');
    const gradient = make('linearGradient');
    check(gradient.gradientUnits.baseVal === SVGUnitTypes.SVG_UNIT_TYPE_OBJECTBOUNDINGBOX, 'gradientUnits initial');
    gradient.gradientUnits.baseVal = 1;
    check(gradient.getAttribute('gradientUnits') === 'userSpaceOnUse', 'enumeration setter');
    check(thrown(() => { gradient.gradientUnits.baseVal = 0; }) === 'TypeError' && thrown(() => { gradient.spreadMethod.baseVal = 9; }) === 'TypeError', 'enumeration errors');
    gradient.setAttribute('spreadMethod', 'bogus');
    check(gradient.spreadMethod.baseVal === SVGGradientElement.SVG_SPREADMETHOD_PAD, 'invalid keyword is the initial value');
    check(gradient.x2.baseVal.valueAsString === '100%' && gradient.y2.baseVal.valueAsString === '0%', 'gradient length initial values');
    gradient.gradientTransform.baseVal.appendItem(svg.createSVGTransform());
    check(gradient.getAttribute('gradientTransform') === 'matrix(1, 0, 0, 1, 0, 0)', 'gradientTransform ' + gradient.getAttribute('gradientTransform'));
    const radial = make('radialGradient'); radial.setAttribute('cx', '30%');
    check(radial.fx.baseVal.valueAsString === '30%' && radial.fy.baseVal.valueAsString === '50%', 'fx defaults to cx');
    const convolve = make('feConvolveMatrix');
    check(convolve.preserveAlpha.baseVal === false && convolve.orderX.baseVal === 3 && convolve.divisor.baseVal === 1, 'convolve initial');
    convolve.preserveAlpha.baseVal = true;
    convolve.setAttribute('order', '3 5'); convolve.setAttribute('kernelMatrix', '1 2 3');
    check(convolve.getAttribute('preserveAlpha') === 'true' && convolve.orderY.baseVal === 5 && convolve.targetY.baseVal === 2, 'integer pair');
    check(convolve.divisor.baseVal === 6 && convolve.kernelMatrix.baseVal.length === 3, 'divisor is the kernel sum');
    convolve.orderY.baseVal = 7;
    check(convolve.getAttribute('order') === '3 7', 'integer pair setter ' + convolve.getAttribute('order'));
    check(convolve.edgeMode.baseVal === SVGFEConvolveMatrixElement.SVG_EDGEMODE_DUPLICATE, 'edgeMode');
    const blur = make('feGaussianBlur');
    blur.setStdDeviation(2, 4);
    check(blur.stdDeviationX.baseVal === 2 && blur.stdDeviationY.baseVal === 4 && blur.getAttribute('stdDeviation') === '2 4', 'setStdDeviation');
    blur.setAttribute('stdDeviation', '3');
    check(blur.stdDeviationY.baseVal === 3, 'implicit second number');
    check(blur.edgeMode.baseVal === 3 && blur.in1.baseVal === '' && blur.x.baseVal.valueAsString === '0%' && blur.width.baseVal.valueAsString === '100%', 'filter primitive defaults');
    blur.in1.baseVal = 'SourceAlpha';
    check(blur.getAttribute('in') === 'SourceAlpha', 'in1 reflects in');
    check(make('filter').x.baseVal.valueAsString === '-10%' && make('mask').maskUnits.baseVal === 2, 'filter and mask');
    check(make('feTurbulence').numOctaves.baseVal === 1 && make('feDropShadow').dx.baseVal === 2, 'filter initial values');
    const use = make('use');
    use.setAttributeNS(XLINK, 'xlink:href', '#a');
    check(use.href.baseVal === '#a', 'xlink:href fallback');
    use.href.baseVal = '#b';
    check(use.getAttributeNS(XLINK, 'href') === '#b' && !use.hasAttribute('href'), 'xlink:href setter');
    use.setAttribute('href', '#c');
    check(use.href.baseVal === '#c' && use.href.animVal === '#c', 'href wins');
    check(rect.className instanceof SVGAnimatedString, 'className');
    rect.className.baseVal = 'a b';
    check(rect.getAttribute('class') === 'a b' && rect.classList.contains('b'), 'className reflects class');
    const a = make('a'); a.target.baseVal = '_blank';
    check(a.getAttribute('target') === '_blank' && a.target instanceof SVGAnimatedString, 'SVGAElement target');
    const image = make('feImage'); image.setAttribute('crossorigin', 'bogus');
    check(image.crossOrigin.baseVal === 'anonymous', 'crossOrigin limited to known values');

    // Marker orientation: SVGAnimatedAngle and orientType.
    const marker = make('marker');
    check(marker.orientType.baseVal === SVGMarkerElement.SVG_MARKER_ORIENT_ANGLE && marker.orientAngle.baseVal.value === 0, 'orient initial');
    marker.setAttribute('orient', '45deg');
    check(marker.orientAngle.baseVal.value === 45 && marker.orientAngle.baseVal.unitType === SVGAngle.SVG_ANGLETYPE_DEG, 'orient angle');
    marker.setAttribute('orient', '0.5turn');
    check(marker.orientAngle.baseVal.value === 180 && marker.orientAngle.baseVal.unitType === 0, 'turn is unknown');
    marker.setOrientToAuto();
    check(marker.orient === 'auto' && marker.orientType.baseVal === 1, 'setOrientToAuto');
    const angle = svg.createSVGAngle(); angle.newValueSpecifiedUnits(SVGAngle.SVG_ANGLETYPE_RAD, 1);
    marker.setOrientToAngle(angle);
    check(marker.getAttribute('orient') === '1rad' && Math.abs(marker.orientAngle.animVal.value - 57.29578) < 1e-3, 'setOrientToAngle');
    marker.orientType.baseVal = SVGMarkerElement.SVG_MARKER_ORIENT_ANGLE;
    check(marker.getAttribute('orient') === '0', 'orientType setter');
    check(marker.markerWidth.baseVal.value === 3 && marker.markerUnits.baseVal === 2, 'marker initial values');

    // List interfaces.
    const text = make('text', svg);
    text.setAttribute('rotate', '10 20,30');
    const rotate = text.rotate.baseVal;
    check(rotate instanceof SVGNumberList && rotate.length === 3 && rotate.getItem(1).value === 20 && rotate[2].value === 30, 'number list');
    const first = rotate.getItem(0);
    rotate.appendItem(svg.createSVGNumber());
    check(text.getAttribute('rotate') === '10 20 30 0', 'appendItem ' + text.getAttribute('rotate'));
    first.value = 5;
    check(text.getAttribute('rotate') === '5 20 30 0', 'item reserializes');
    text.setAttribute('rotate', '1');
    check(rotate.length === 1 && rotate.getItem(0) === first && first.value === 1, 'synchronization keeps items');
    check(thrown(() => text.rotate.animVal.appendItem(svg.createSVGNumber())) === 'NoModificationAllowedError', 'animVal list is read only');
    check(thrown(() => rotate.getItem(5)) === 'IndexSizeError', 'getItem range');
    const appended = rotate.appendItem(first);
    check(appended !== first && appended.value === 1, 'an attached item is copied');
    text.setAttribute('x', '10 20%');
    const xs = text.x.baseVal;
    check(xs.length === 2 && xs.getItem(1).unitType === 2 && xs.getItem(1).value === 40, 'length list ' + xs.getItem(1).value);
    xs.insertItemBefore(svg.createSVGLength(), 0);
    check(text.getAttribute('x') === '0 10 20%', 'insertItemBefore ' + text.getAttribute('x'));
    text.removeAttribute('rotate');
    text.style.fontSize='10px';
    text.textContent = 'ABC';
    const retained = xs[0];
    text.setAttribute('x', 'calc(5% + 1em), min(90px, 50%) 10\\65 m');
    text.setAttribute('y', 'calc(10% + 1em)');
    text.setAttribute('dx', 'calc(5% + 1px) 2 3');
    text.setAttribute('dy', 'calc(5% + 1px) 4 5');
    check(xs.length===3 && xs[0]===retained && retained.value===20 && xs[1].value===90 &&
        xs[2].value===100 && xs[2].unitType===3, 'nested length list ' + xs.length);
    check(text.dx.baseVal[0].value===11 && text.dy.animVal[0].value===6 && text.y.baseVal[0].value===20,
        'percentage axes in text lists');
    const firstCell = text.getExtentOfChar(0);
    check(Math.abs(firstCell.x-31)<0.01,'resolved text origin ' + firstCell.x);
    retained.value=34;
    check(text.getAttribute('x').startsWith('34 ') && xs[1].value===90, 'unmodified components survive reserialization');
    text.setAttribute('x','1em/**/2em,4%');
    check(xs.length===3 && xs[0].value===10 && xs[1].value===20 && xs[2].value===8,'comment boundary');
    for (const bad of ['min(10px, 5%) 7px,', ', 1em', '4em,,6px', '1em2em', '12 calc(1em + 2s)']) {
        text.setAttribute('x',bad);
        check(xs.length===0, 'invalid component in length list ' + bad);
    }
    check(retained.value===16, 'detached list object uses initial metrics');
    const polygon = make('polygon', svg);
    polygon.setAttribute('points', '0,0 10,10 20');
    const points = polygon.points;
    check(points instanceof SVGPointList && points.length === 2 && points.getItem(1).x === 10 && points.getItem(0) instanceof DOMPoint, 'point list');
    points.getItem(1).x = 15;
    check(polygon.getAttribute('points') === '0,0 15,10', 'point reserializes ' + polygon.getAttribute('points'));
    points.appendItem(svg.createSVGPoint());
    check(polygon.getAttribute('points') === '0,0 15,10 0,0', 'appended point');
    check(polygon.animatedPoints !== points && polygon.animatedPoints.length === 3, 'animatedPoints is distinct');
    check(thrown(() => { polygon.animatedPoints.getItem(0).x = 1; }) === 'NoModificationAllowedError', 'animatedPoints items are read only');
    const group = make('g', svg);
    group.systemLanguage.appendItem('en'); group.systemLanguage.appendItem('fr');
    check(group.getAttribute('systemLanguage') === 'en, fr' && group.systemLanguage.getItem(1) === 'fr', 'systemLanguage');
    group.setAttribute('requiredExtensions', 'http://a.example/ http://b.example/');
    check(group.requiredExtensions.length === 2 && group.requiredExtensions instanceof SVGStringList, 'requiredExtensions');

    const svgScript = make("script");
    check(svgScript.async && !svgScript.hasAttribute("async") && !svgScript.defer, "new script has force async");
    svgScript.async = false;
    check(!svgScript.async && !svgScript.hasAttribute("async"),"clear force async");
    svgScript.setAttribute("async","false");
    check(svgScript.async,"boolean async");
    svgScript.removeAttribute("async");
    check(!svgScript.async,"async attribute clears force flag");
    svgScript.defer = true;
    check(svgScript.getAttribute("defer")==="" && !svgScript.async, "independent defer flag");
    check(thrown(()=>Object.getOwnPropertyDescriptor(SVGScriptElement.prototype,"async").get.call(circle))==="TypeError","async receiver");
    const defs=make("defs",svg), hiddenShape=make("circle",defs);
    const liveShape=make("rect",svg);
    for (const target of [defs,hiddenShape,liveShape]) target.setAttribute("tabindex","0");
    liveShape.focus();
    check(document.activeElement === liveShape,"focus live SVG shape");
    defs.focus(); hiddenShape.focus();
    check(document.activeElement === liveShape,"never-rendered SVG cannot take focus");
    const anchor=make("a",svg);
    anchor.setAttributeNS(XLINK,"xlink:href","#shape");
    anchor.focus();
    check(document.activeElement===anchor,"XLink anchor is focusable");
    anchor.blur();

    // Transforms 1 #svg-transform, Transforms 2 #ctm and Web Animations
    // #update-animations-and-send-events. Matrix reads sample even paused
    // effects synchronously. A CSS declaration overrides its attribute.
    {
        const view = make('svg', document.body);
        view.setAttribute('width', '200'); view.setAttribute('height', '100');
        const layer = make('g', view), shape = make('rect', layer);
        shape.setAttribute('x', '30'); shape.setAttribute('y', '40');
        shape.setAttribute('width', '40'); shape.setAttribute('height', '20');
        layer.setAttribute('transform', 'translate(5,10)');
        function matrix(want, why) {
            const m = shape.getCTM(), got = [m.a, m.b, m.c, m.d, m.e, m.f];
            check(got.every((v, i) => Math.abs(v - want[i]) < 0.01), why + ': ' + got);
        }
        layer.style.scale = '4';
        matrix([4, 0, 0, 4, 20, 40], 'scale and SVG attribute');
        layer.style.scale = '2';
        layer.style.translate = 'calc(25% - 4px) 3px';
        matrix([2, 0, 0, 2, 56, 23], 'new scale and translate');
        layer.style.transform = 'none';
        matrix([2, 0, 0, 2, 46, 3], 'override presentation hint');
        layer.style.cssText = 'transform:scale(3)';
        const effect = layer.animate([{transform:'scale(4)'},{transform:'scale(2)'}],
                                     {duration:1000, fill:'forwards'});
        effect.pause();
        effect.currentTime = 0;
        matrix([4, 0, 0, 4, 0, 0], 'initial sample');
        effect.currentTime = 1000;
        matrix([2, 0, 0, 2, 0, 0], 'paused sample');
        effect.cancel();
        matrix([3, 0, 0, 3, 0, 0], 'underlying transform');
        layer.style.transform = 'none';
        shape.style.cssText = 'transform-box:fill-box;transform-origin:center;rotate:90deg;scale:200%';
        matrix([0, 2, -2, 0, 150, -50], 'origin of transformed shape');
        shape.setAttribute('width', '60');
        matrix([0, 2, -2, 0, 160, -70], 'origin after geometry change');
        view.remove();
    }

    // SVGStyleElement includes LinkStyle.
    const style = make('style', svg);
    style.textContent = 'rect { fill: red }';
    check(style.sheet instanceof CSSStyleSheet && style.sheet.ownerNode === style && style.sheet.cssRules.length === 1, 'SVG style sheet');
    return 'svg-animated-values-ok';
})()
