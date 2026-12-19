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
    }
    return "stroke-ok";
})()
