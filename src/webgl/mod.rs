//! WebGL over the system EGL/OpenGL ES driver. The browser-facing validation,
//! resource ownership and shader preparation are Rust; the driver is loaded on
//! the first context request. No ANGLE or bundled native compiler is used.
//!
//! Normative sources: Khronos WebGL 1.0, local snapshot 3b7a7538 (2026-09-06),
//! https://registry.khronos.org/webgl/specs/latest/1.0/; OpenGL ES 2.0.25;
//! GLSL ES 1.00.17; EGL 1.5 §§3.5 and 3.7. Contexts belong to the page actor,
//! while the canonical DOM owns the presentation bitmap consumed by both UIs.

//! WebGL 2.0 (Khronos 39443210, 2026-11-19), context creation, vertex arrays,
//! GLSL ES 3.00 and differences from WebGL 1.0. This is a subset of the
//! GLES 3 API: e.g. 3D textures and transform feedback aren't exposed.

mod color_space;
mod context;
mod driver;
mod objects;
mod shader;
mod textures;
mod vertex_arrays;
pub(crate) use context::{Attributes, Context, Reply};
pub(crate) const PAGE_BUDGET: usize = 256 * 1024 * 1024;
