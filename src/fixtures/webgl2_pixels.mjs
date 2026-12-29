// WebGL 2.0 context creation, VAOs, fixed restart and NPOT texture access.
(() => {
    const check = (ok, message) => { if (!ok) throw Error(message); };
    const canvas = document.createElement("canvas");
    canvas.width = canvas.height = 4;
    const gl = canvas.getContext("webgl2", {alpha:false});
    check(gl instanceof WebGL2RenderingContext && !(gl instanceof WebGLRenderingContext), "interface");
    check(canvas.getContext("webgl2", {get alpha(){throw Error("options read twice");}}) === gl, "identity");
    check(canvas.getContext("webgl") === null && canvas.getContext("2d") === null, "exclusive mode");
    check(gl.getParameter(gl.VERSION).startsWith("WebGL 2.0"), "version");
    check(gl.getParameter(gl.SHADING_LANGUAGE_VERSION).startsWith("WebGL GLSL ES 3.00"), "shader version");
    check(!gl.getExtension("OES_element_index_uint") && !gl.getExtension("OES_vertex_array_object"), "core features");
    const offscreen = new OffscreenCanvas(2,2);
    const other = offscreen.getContext("webgl2");
    check(other instanceof WebGL2RenderingContext && offscreen.getContext("webgl2") === other &&
        offscreen.getContext("webgl") === null, "offscreen mode");
    const array = gl.createVertexArray();
    check(array instanceof WebGLVertexArrayObject && !gl.isVertexArray(array), "unbound array");
    other.bindVertexArray(array);
    check(other.getError() === other.INVALID_OPERATION, "cross-context array");
    gl.bindVertexArray(array);
    check(gl.isVertexArray(array) && gl.getParameter(gl.VERTEX_ARRAY_BINDING) === array, "array binding");
    gl.bindBuffer(gl.ARRAY_BUFFER, gl.createBuffer());
    gl.bufferData(gl.ARRAY_BUFFER, new Float32Array([-1,-1,3,-1,-1,3]), gl.STATIC_DRAW);
    gl.enableVertexAttribArray(0);
    gl.vertexAttribPointer(0,2,gl.FLOAT,false,0,0);
    gl.bindBuffer(gl.ELEMENT_ARRAY_BUFFER, gl.createBuffer());
    gl.bufferData(gl.ELEMENT_ARRAY_BUFFER, new Uint32Array([0xffffffff,0,1,2]), gl.STATIC_DRAW);
    gl.bindVertexArray(null);
    check(gl.getParameter(gl.ELEMENT_ARRAY_BUFFER_BINDING) === null, "default element buffer");
    gl.bindVertexArray(array);

    const program = gl.createProgram();
    function attach(type, text) {
        const shader = gl.createShader(type);
        gl.shaderSource(shader, "#version 300 es\nprecision highp float;\n" + text);
        gl.compileShader(shader);
        check(gl.getShaderParameter(shader, gl.COMPILE_STATUS), gl.getShaderInfoLog(shader));
        gl.attachShader(program, shader);
        gl.deleteShader(shader);
    }
    attach(gl.VERTEX_SHADER, "layout(location=0) in vec2 p; out vec2 uv; void main(){uv=p;gl_Position=vec4(p,0.,1.);}");
    attach(gl.FRAGMENT_SHADER, "in vec2 uv; uniform sampler2D mask; out vec4 color;" +
        "void main(){color=vec4(texelFetch(mask,ivec2(1,0),0).r,2.*fwidth(uv.x),0.,1.);}");
    gl.linkProgram(program);
    check(gl.getProgramParameter(program, gl.LINK_STATUS), gl.getProgramInfoLog(program));
    gl.useProgram(program);
    const target = gl.TEXTURE_2D;
    gl.bindTexture(target, gl.createTexture());
    gl.pixelStorei(gl.UNPACK_ALIGNMENT,1);
    gl.texImage2D(target,0,gl.R8,3,1,0,gl.RED,gl.UNSIGNED_BYTE,new Uint8Array([0,127]));
    check(gl.getError() === gl.INVALID_OPERATION, "short upload");
    gl.texImage2D(target,0,gl.R8,3,1,0,gl.RED,gl.UNSIGNED_BYTE,new Uint8Array([0,127,0]));
    gl.generateMipmap(target);
    gl.drawElements(gl.TRIANGLES,4,gl.UNSIGNED_INT,0);
    const pixel = new Uint8Array(4);
    gl.readPixels(2,2,1,1,gl.RGBA,gl.UNSIGNED_BYTE,pixel);
    check(gl.getError() === gl.NO_ERROR && pixel.join() === "127,255,0,255", "indexed pixels " + pixel);
    gl.deleteVertexArray(array);
    check(!gl.isVertexArray(array) && gl.getParameter(gl.VERTEX_ARRAY_BINDING) === null, "delete bound array");
    const one = document.createElement("canvas").getContext("webgl");
    check(one.canvas.getContext("webgl2") === null && !one.createVertexArray && !one.R8, "WebGL 1 isolation");
    check(one.getError !== gl.getError, "distinct interface mixin members");
    for (const wrongReceiver of [
        () => one.drawArrays.call(gl, gl.TRIANGLES, 0, 3),
        () => gl.drawArrays.call(one, gl.TRIANGLES, 0, 3),
        () => gl.getParameter.call(one, gl.VERSION),
        () => Object.getOwnPropertyDescriptor(WebGLRenderingContext.prototype, "canvas").get.call(gl),
    ]) {
        let threw = false;
        try { wrongReceiver(); } catch (error) { threw = error instanceof TypeError; }
        check(threw, "context version brand check");
    }
    return "webgl2-pixels-ok";
})()
