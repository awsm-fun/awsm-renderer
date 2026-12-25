//! The sky on the forward path (`OpaquePath::Forward`): one fullscreen triangle
//! in the world pass, after the opaque meshes, at the far plane. On the
//! visibility path the opaque compute pass writes the sky instead.

pub mod render_pass;
pub mod shader;
