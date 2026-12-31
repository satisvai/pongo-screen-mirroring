use eframe::egui;
use eframe::egui_glow;
use eframe::glow::{self, HasContext};
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};

const VERT_SRC: &str = r#"#version 330 core
out vec2 v_uv;
void main() {
    vec2 pos[3] = vec2[3](
        vec2(-1.0, -3.0),
        vec2( 3.0,  1.0),
        vec2(-1.0,  1.0)
    );
    vec2 uv[3] = vec2[3](
        vec2(0.0, 2.0),
        vec2(2.0, 0.0),
        vec2(0.0, 0.0)
    );
    gl_Position = vec4(pos[gl_VertexID], 0.0, 1.0);
    v_uv = uv[gl_VertexID];
}
"#;

const FRAG_SRC: &str = r#"#version 330 core
in vec2 v_uv;
out vec4 frag_color;
uniform sampler2D u_tex_y;
uniform sampler2D u_tex_uv;
void main() {
    float y_raw = texture(u_tex_y, v_uv).r;
    vec2 uv_raw = texture(u_tex_uv, v_uv).rg;

    float y = (y_raw - 16.0 / 255.0) * 1.16438356;
    float u = uv_raw.x - 0.5;
    float v = uv_raw.y - 0.5;

    float r = y + 1.79274107 * v;
    float g = y - 0.21324861 * u - 0.53290933 * v;
    float b = y + 2.11240179 * u;

    frag_color = vec4(clamp(vec3(r, g, b), 0.0, 1.0), 1.0);
}
"#;

pub struct FrameSlot {
    pub width: u32,
    pub height: u32,
    pub y_plane: Vec<u8>,
    pub uv_plane: Vec<u8>,
    pub generation: u64,
}

impl FrameSlot {
    pub fn empty() -> Self {
        Self {
            width: 0,
            height: 0,
            y_plane: Vec::new(),
            uv_plane: Vec::new(),
            generation: 0,
        }
    }
}

struct DeviceGlTextures {
    width: u32,
    height: u32,
    y_tex: glow::Texture,
    uv_tex: glow::Texture,
    uploaded_gen: u64,
}

pub struct Nv12Renderer {
    program: glow::Program,
    vao: glow::VertexArray,
    u_tex_y: Option<glow::UniformLocation>,
    u_tex_uv: Option<glow::UniformLocation>,
    textures: HashMap<String, DeviceGlTextures>,
}

impl Nv12Renderer {
    pub fn new(gl: &glow::Context) -> Self {
        unsafe {
            let program = gl.create_program().expect("create GL program");
            let vs = compile_shader(gl, glow::VERTEX_SHADER, VERT_SRC);
            let fs = compile_shader(gl, glow::FRAGMENT_SHADER, FRAG_SRC);
            gl.attach_shader(program, vs);
            gl.attach_shader(program, fs);
            gl.link_program(program);
            assert!(
                gl.get_program_link_status(program),
                "NV12 shader link error: {}",
                gl.get_program_info_log(program)
            );
            gl.detach_shader(program, vs);
            gl.detach_shader(program, fs);
            gl.delete_shader(vs);
            gl.delete_shader(fs);

            let vao = gl.create_vertex_array().expect("create VAO");
            let u_tex_y = gl.get_uniform_location(program, "u_tex_y");
            let u_tex_uv = gl.get_uniform_location(program, "u_tex_uv");

            Self {
                program,
                vao,
                u_tex_y,
                u_tex_uv,
                textures: HashMap::new(),
            }
        }
    }

    pub fn prune_unused(&mut self, gl: &glow::Context, active_ids: &HashSet<String>) {
        self.textures.retain(|id, tex| {
            if active_ids.contains(id) {
                true
            } else {
                unsafe {
                    gl.delete_texture(tex.y_tex);
                    gl.delete_texture(tex.uv_tex);
                }
                false
            }
        });
    }

    pub fn paint_device(
        &mut self,
        gl: &glow::Context,
        device_id: &str,
        slot: &Arc<Mutex<FrameSlot>>,
    ) {
        let Ok(frame) = slot.lock() else {
            return;
        };
        if frame.width < 2
            || frame.height < 2
            || frame.y_plane.is_empty()
            || frame.uv_plane.is_empty()
        {
            return;
        }
        let w = frame.width & !1;
        let h = frame.height & !1;
        let expected_y = (w as usize) * (h as usize);
        let expected_uv = (w as usize) * ((h / 2) as usize);
        if frame.y_plane.len() < expected_y || frame.uv_plane.len() < expected_uv {
            return;
        }

        let needs_recreate = self
            .textures
            .get(device_id)
            .map(|t| t.width != w || t.height != h)
            .unwrap_or(true);

        if needs_recreate {
            if let Some(old) = self.textures.remove(device_id) {
                unsafe {
                    gl.delete_texture(old.y_tex);
                    gl.delete_texture(old.uv_tex);
                }
            }
            let created = unsafe { create_device_textures(gl, w, h) };
            self.textures.insert(device_id.to_string(), created);
        }

        let entry = self.textures.get_mut(device_id).unwrap();
        unsafe {
            if entry.uploaded_gen != frame.generation {
                gl.pixel_store_i32(glow::UNPACK_ALIGNMENT, 1);

                gl.bind_texture(glow::TEXTURE_2D, Some(entry.y_tex));
                gl.tex_sub_image_2d(
                    glow::TEXTURE_2D,
                    0,
                    0,
                    0,
                    w as i32,
                    h as i32,
                    glow::RED,
                    glow::UNSIGNED_BYTE,
                    glow::PixelUnpackData::Slice(Some(&frame.y_plane[..expected_y])),
                );

                gl.bind_texture(glow::TEXTURE_2D, Some(entry.uv_tex));
                gl.tex_sub_image_2d(
                    glow::TEXTURE_2D,
                    0,
                    0,
                    0,
                    (w / 2) as i32,
                    (h / 2) as i32,
                    glow::RG,
                    glow::UNSIGNED_BYTE,
                    glow::PixelUnpackData::Slice(Some(&frame.uv_plane[..expected_uv])),
                );

                gl.pixel_store_i32(glow::UNPACK_ALIGNMENT, 4);
                entry.uploaded_gen = frame.generation;
            }

            gl.use_program(Some(self.program));
            gl.bind_vertex_array(Some(self.vao));

            gl.active_texture(glow::TEXTURE0);
            gl.bind_texture(glow::TEXTURE_2D, Some(entry.y_tex));
            gl.uniform_1_i32(self.u_tex_y.as_ref(), 0);

            gl.active_texture(glow::TEXTURE1);
            gl.bind_texture(glow::TEXTURE_2D, Some(entry.uv_tex));
            gl.uniform_1_i32(self.u_tex_uv.as_ref(), 1);

            gl.draw_arrays(glow::TRIANGLES, 0, 3);

            gl.bind_vertex_array(None);
            gl.use_program(None);
            gl.active_texture(glow::TEXTURE0);
            gl.bind_texture(glow::TEXTURE_2D, None);
        }
    }
}

unsafe fn compile_shader(gl: &glow::Context, kind: u32, src: &str) -> glow::Shader {
    let shader = gl.create_shader(kind).expect("create shader");
    gl.shader_source(shader, src);
    gl.compile_shader(shader);
    assert!(
        gl.get_shader_compile_status(shader),
        "NV12 shader compile error: {}",
        gl.get_shader_info_log(shader)
    );
    shader
}

unsafe fn create_device_textures(gl: &glow::Context, width: u32, height: u32) -> DeviceGlTextures {
    let y_tex = gl.create_texture().expect("create Y texture");
    gl.bind_texture(glow::TEXTURE_2D, Some(y_tex));
    gl.tex_parameter_i32(glow::TEXTURE_2D, glow::TEXTURE_MIN_FILTER, glow::LINEAR as i32);
    gl.tex_parameter_i32(glow::TEXTURE_2D, glow::TEXTURE_MAG_FILTER, glow::LINEAR as i32);
    gl.tex_parameter_i32(glow::TEXTURE_2D, glow::TEXTURE_WRAP_S, glow::CLAMP_TO_EDGE as i32);
    gl.tex_parameter_i32(glow::TEXTURE_2D, glow::TEXTURE_WRAP_T, glow::CLAMP_TO_EDGE as i32);
    gl.tex_image_2d(
        glow::TEXTURE_2D,
        0,
        glow::R8 as i32,
        width as i32,
        height as i32,
        0,
        glow::RED,
        glow::UNSIGNED_BYTE,
        glow::PixelUnpackData::Slice(None),
    );

    let uv_tex = gl.create_texture().expect("create UV texture");
    gl.bind_texture(glow::TEXTURE_2D, Some(uv_tex));
    gl.tex_parameter_i32(glow::TEXTURE_2D, glow::TEXTURE_MIN_FILTER, glow::LINEAR as i32);
    gl.tex_parameter_i32(glow::TEXTURE_2D, glow::TEXTURE_MAG_FILTER, glow::LINEAR as i32);
    gl.tex_parameter_i32(glow::TEXTURE_2D, glow::TEXTURE_WRAP_S, glow::CLAMP_TO_EDGE as i32);
    gl.tex_parameter_i32(glow::TEXTURE_2D, glow::TEXTURE_WRAP_T, glow::CLAMP_TO_EDGE as i32);
    gl.tex_image_2d(
        glow::TEXTURE_2D,
        0,
        glow::RG8 as i32,
        (width / 2) as i32,
        (height / 2) as i32,
        0,
        glow::RG,
        glow::UNSIGNED_BYTE,
        glow::PixelUnpackData::Slice(None),
    );

    gl.bind_texture(glow::TEXTURE_2D, None);

    DeviceGlTextures {
        width,
        height,
        y_tex,
        uv_tex,
        uploaded_gen: 0,
    }
}

pub fn make_nv12_paint_callback(
    rect: egui::Rect,
    device_id: String,
    frame: Arc<Mutex<FrameSlot>>,
    renderer: Arc<Mutex<Nv12Renderer>>,
) -> egui::PaintCallback {
    egui::PaintCallback {
        rect,
        callback: Arc::new(egui_glow::CallbackFn::new(move |_info, painter| {
            if let Ok(mut r) = renderer.lock() {
                r.paint_device(painter.gl(), &device_id, &frame);
            }
        })),
    }
}
