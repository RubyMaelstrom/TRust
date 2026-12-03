TRust owned fork of vello_gpu_shaders 0.4.0 from crates.io (formerly
vello_sparse_shaders). Upstream revision: b7e8f523b45c07a5edb806bb7241ef5afe34a882
Rebased from the 0.3.0 fork on 2026-12-03.

Adds native color-matrix filter support for CSS Filter Effects 1.
Color operations use straight-alpha sRGB components, clamp each result, and
return premultiplied pixels. CPU and GPU share the same matrix contract.
The GPU shader packet grows to hold a complete 4-by-5 matrix.
The color-matrix pass loads its five matrix texels with constant swizzles:
upstream's no_dynamic_indexing build lint rejects dynamically indexed vectors.
