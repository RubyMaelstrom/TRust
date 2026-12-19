(() => {
    const check = (v, m) => {if (!v) throw Error(m)};
    for (const canvas of [document.createElement("canvas"), new OffscreenCanvas(100,100)]) {
        const ctx = canvas.getContext("2d");
        check(ctx.miterLimit === 10 && ctx.lineWidth === 1 && ctx.lineJoin === "miter", "initial stroke");
        ctx.beginPath(); ctx.moveTo(25,65); ctx.lineTo(30,35); ctx.lineTo(35,65);
        ctx.lineWidth = 4;
        check(ctx.isPointInStroke(30,27), "default acute join");
        ctx.miterLimit = 4;
        check(!ctx.isPointInStroke(30,27), "shortened miter");
        ctx.lineWidth = 0.3; ctx.miterLimit = 1 + Number.EPSILON;
        ctx.save();
        ctx.lineWidth = Number.MIN_VALUE; ctx.miterLimit = Number.MAX_VALUE;
        for (const v of [0, -1, Infinity, -Infinity, NaN]) { ctx.lineWidth = v; ctx.miterLimit = v; }
        check(ctx.lineWidth === Number.MIN_VALUE && ctx.miterLimit === Number.MAX_VALUE, "line style doubles");
        ctx.restore();
        check(ctx.lineWidth === 0.3 && ctx.miterLimit === 1 + Number.EPSILON, "saved line styles");
        ctx.reset();
        check(ctx.lineWidth === 1 && ctx.miterLimit === 10, "reset stroke");
        ctx.miterLimit = 2; canvas.width = canvas.width;
        check(ctx.miterLimit === 10, "resize stroke");
        const alpha = (x,y) => ctx.getImageData(x,y,1,1).data[3];
        ctx.beginPath(); ctx.rect(72,72,8,8);
        ctx.lineWidth = 20;
        ctx.lineCap = "round";
        ctx.strokeRect(15,20,40,0);
        check(alpha(10,20) === 0 && alpha(40,20) === 255, "collapsed rectangle has no caps");
        ctx.lineJoin = "round";
        ctx.lineCap = "butt";
        ctx.strokeRect(20,65,0,-20);
        check(alpha(20,70) === 255 && alpha(20,40) === 255, "join on both ends");
        ctx.strokeRect(51,56,0,0);
        check(alpha(51,56) === 0, "point has no stroke");
        check(ctx.isPointInPath(75,75) && !ctx.isPointInPath(40,20), "current path preserved");
    }
    return "stroke-ok";
})()
