// HTML fillStyle, strokeStyle, shadowColor and CanvasGradient.addColorStop.
// CSS Color 4 #parse-a-css-color-value and CSS Color 5 relative colors.
(function () {
    function check(ok, detail) { if (!ok) throw Error(detail); }
    const html = document.createElement("html"), body = document.createElement("body");
    document.appendChild(html);
    html.appendChild(body);
    const c = document.createElement("canvas");
    c.width = c.height = 4;
    body.appendChild(c);
    const g = c.getContext("2d");
    const paint = () => {
        g.fillRect(0,0,4,4);
        return Array.from(g.getImageData(1,1,1,1).data).join(",");
    };
    body.style.color = "lime";
    g.fillStyle = "currentColor";
    body.style.color = "red";
    check(g.fillStyle === "#00ff00" && paint() === "0,255,0,255", "currentColor captured before repaint " + g.fillStyle);
    for (const property of ["fillStyle","strokeStyle","shadowColor"]) {
        g[property] = "grey";
        check(g[property] === "#808080", property + " grey " + g[property]);
        for (const bad of ["rgb(100%, 0, 0)", "hsla(0, 0, 0%, .4)", "red blue","rgb(1 2 3) invalid"]) {
            g[property] = bad;
            check(g[property] === "#808080", property + " accepted " + bad);
        }
        g[property] = "hsl( -240 , 100% , 50% )";
        check(g[property] === "#00ff00", property + " hsl " + g[property]);
        g[property] = "rgb(0, 0, 255";
        check(g[property] === "#0000ff", property + " CSS EOF " + g[property]);
        g[property] = "color-mix(in srgb,currentColor,blue)";
        check(g[property] === "color(srgb 0.5 0 0.5)", property + " color-mix " + g[property]);
        g[property] = "rgb(from currentColor g r b)";
        check(g[property] === "color(srgb 0 1 0)", property + " relative " + g[property]);
    }
    const gradient = g.createLinearGradient(0,0,4,0);
    gradient.addColorStop(0, "currentColor");
    gradient.addColorStop(1, "currentColor");
    g.fillStyle = gradient;
    check(paint() === "0,0,0,255", "gradient has no element context");
    c.style.colorScheme = "dark";
    g.fillStyle = "light-dark(red,lime)";
    check(paint() === "0,255,0,255", "used scheme " + g.fillStyle);
    g.fillStyle = "ThreeDDarkShadow";
    check(/^#[0-9a-f]{6}$/.test(g.fillStyle) && g.fillStyle !== "#00ff00","system color " + g.fillStyle);
    const detached = document.createElement("canvas");
    const x = detached.getContext("2d");
    x.fillStyle = "lime";
    x.fillStyle = "currentColor";
    check(x.fillStyle === "#000000","detached fallback " + x.fillStyle);
    detached.style.color = "rgb(12, 34, 56)";
    x.strokeStyle = "currentColor";
    check(x.strokeStyle === "#000000","detached declarations have no used color " + x.strokeStyle);
    detached.style.fontSize = "22px";
    x.fillStyle = "rgb(calc(1em / 1px) 0 0)";
    check(x.fillStyle === "#100000", "detached color lengths use initial units " + x.fillStyle);
    x.font = "2em sans-serif";
    check(x.font === "20px sans-serif","detached font uses the canvas default " + x.font);
    body.appendChild(detached);
    x.shadowColor = "currentColor";
    check(x.shadowColor === "#0c2238", "reattached color " + x.shadowColor);
    detached.remove();
    check(x.shadowColor === "#0c2238", "assignment captures the resolved color");
    x.shadowColor = "currentColor";
    check(x.shadowColor === "#000000","removed shadow " + x.shadowColor);
    const host = body.appendChild(document.createElement("div"));
    const root = host.attachShadow({mode:"closed"});
    const slot = root.appendChild(document.createElement("slot"));
    slot.name = "paint";
    host.appendChild(detached);
    x.fillStyle = "currentColor";
    x.font = "2em sans-serif";
    check(x.fillStyle === "#000000" && x.font === "20px sans-serif", "unassigned light child");
    detached.slot="paint";
    x.fillStyle = "currentColor";
    x.font = "2em sans-serif";
    check(x.fillStyle === "#0c2238" && x.font === "44px sans-serif","slotted canvas");
    host.style.display="none";
    x.strokeStyle = "currentColor";
    x.font = "2em sans-serif";
    check(x.strokeStyle === "#0c2238" && x.font === "20px sans-serif",
          "display:none retains style but has no box for relative font keywords");
    // CSS Values 4 #font-relative-lengths and CSS Color 4
    // #parse-a-css-color-value. Without an element use initial metrics.
    const off = new OffscreenCanvas(1, 1).getContext("2d");
    off.fillStyle = "rgb(calc(1em / 1px) 0 0)";
    check(off.fillStyle === "#100000", "initial em for canvas colors " + off.fillStyle);
    c.style.fontSize = "27px";
    g.fillStyle = "rgb(calc(1em / 1px) 0 0)";
    check(g.fillStyle === "#1b0000", "element em for canvas colors " + g.fillStyle);
    return "colors-ok";
})();
