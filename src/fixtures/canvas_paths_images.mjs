// Native path and decoded-image pixel regression fixture.
(function () {
    function check(value, message) { if (!value) throw Error(message); }
    function pixel(ctx,x,y) { return Array.from(ctx.getImageData(x,y,1,1).data).join(','); }
    const c = document.createElement('canvas'); c.width=32; c.height=32;
    const ctx = c.getContext('2d');
    ctx.fillStyle='red'; ctx.beginPath(); ctx.roundRect(0,0,32,32,12); ctx.fill();
    check(pixel(ctx,16,16)==='255,0,0,255' && pixel(ctx,0,0)==='0,0,0,0','rounded rectangle interior and exterior');
    c.width=8;c.height=8; ctx.beginPath(); ctx.moveTo(0,0); ctx.arcTo(8,0,8,8,4); ctx.lineTo(0,8); ctx.closePath(); ctx.fill();
    check(pixel(ctx,2,2)==='0,0,0,255' && pixel(ctx,7,0)==='0,0,0,0','tangent arc geometry');
    ctx.reset(); ctx.lineWidth=2; ctx.setLineDash([2,2]); ctx.beginPath(); ctx.moveTo(0,4); ctx.lineTo(8,4); ctx.stroke();
    check(pixel(ctx,1,4)==='0,0,0,255' && pixel(ctx,3,4)==='0,0,0,0','native dash gaps');
    ctx.save(); ctx.setLineDash([1]); ctx.lineDashOffset=0.125; ctx.restore();
    check(ctx.getLineDash().join(',')==='2,2' && ctx.lineDashOffset===0,'saved dash state');
    // HTML #trace-a-path: isolated points are not round dots. Keep a
    // nondegenerate curve whose endpoint happens to equal its start.
    for (const colorType of ["unorm8","float16"]) {
        const g = new OffscreenCanvas(16,16).getContext("2d",{colorType});
        g.lineCap = g.lineJoin = "round"; g.lineWidth=6;
        g.beginPath(); g.moveTo(8,8); g.lineTo(8,8); g.closePath();
        g.moveTo(8,8); g.bezierCurveTo(8,8,8,8,8,8); g.quadraticCurveTo(8,8,8,8);
        g.rect(8,8,0,0); g.strokeRect(8,8,0,0);
        check(!g.isPointInStroke(8,8),"point-only subpaths have no stroke");
        g.stroke();
        check(pixel(g,8,8)==="0,0,0,0","zero-length round strokes " + colorType);
        g.moveTo(2,8); g.bezierCurveTo(14,0,14,16,2,8); g.stroke();
        check(g.isPointInStroke(11,8) && pixel(g,11,8)==="0,0,0,255","returning curve "+colorType);
        g.reset(); g.beginPath(); g.moveTo(3,3); g.lineTo(3,3); g.stroke();
        g.lineTo(9,3);
        check(g.isPointInStroke(6,3),"pruning must not change the current path");
        g.reset(); g.scale(Number.MAX_VALUE,Number.MAX_VALUE);
        g.rect(-10,-10,20,20);
        check(g.isPointInPath(0,0) && g.isPointInPath(0,0,"evenodd"),"large finite transformed rectangle");
        g.reset(); g.scale(0,0); g.rect(-10,-10,20,20);
        check(!g.isPointInPath(0,0),"collapsed rectangle");
        g.reset(); g.scale(20,20); g.setLineDash([10,21.4159]);
        g.ellipse(6,10,5,5,0,2*Math.PI,0,false);
        check(g.isPointInStroke(220,200) && g.isPointInStroke(82,292.6) && !g.isPointInStroke(74.8,289.2),"transformed dashed arc");
    }
    ctx.reset(); ctx.fillStyle='red'; ctx.fillRect(0,0,4,8); ctx.fillStyle='lime'; ctx.fillRect(4,0,4,8);
    const img = new Image();
    globalThis.canvasDecodedImageResult = 'pending';
    img.onload = function () {
        ctx.clearRect(0,0,8,8); ctx.drawImage(img,0,0);
        check(pixel(ctx,1,1)==='255,0,0,255' && pixel(ctx,6,1)==='0,255,0,255','decoded image uses natural pixels not element dimensions');
        globalThis.canvasDecodedImageResult = 'canvas-paths-images-ok';
    };
    img.src=c.toDataURL(); img.width=123; img.height=456;
    return 'canvas-paths-images-pending';
})();
