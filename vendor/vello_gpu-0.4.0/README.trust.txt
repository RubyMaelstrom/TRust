TRust owned fork of vello_gpu 0.4.0 from crates.io.
Upstream revision: b7e8f523b45c07a5edb806bb7241ef5afe34a882
Rebased from the 0.3.0 fork on 2026-12-03.

The shared sparse shader filter packet includes a 4-by-5 matrix for
CSS Filter Effects 1 #feColorMatrixElement. The CPU and GPU use the same
straight-alpha sRGB components and clamp after each operation.

Scene::bind_pixmap_paints lets the native adapter bind uploaded textures
for uncached bitmap glyphs and CPU-rasterized effects. Regular images,
video, and transient pixmaps use Vello's external texture binding API.
The desktop adapter retains and releases their texture bindings.
