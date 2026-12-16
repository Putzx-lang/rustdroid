//! Direct3D 11 renderer: YUV planes are uploaded as textures and converted
//! to RGB in a pixel shader, so the CPU neither scales nor color-converts
//! frames. This removes the two most expensive per-frame CPU stages of the
//! GDI path (YUV->BGRA + blit), which is what made the picture judder on a
//! weak laptop even after the pipeline became latest-frame only.
//!
//! Presentation uses a flip-model swap chain with maximum frame latency 1:
//! at most one frame is ever queued inside DXGI, so vsync pacing (stable
//! frame intervals, no tearing) does not turn into queueing delay. If
//! anything here fails (old driver, no D3D11), the caller falls back to the
//! GDI renderer permanently for the session; video never depends on the GPU.

#![allow(unsafe_code)]

use std::ffi::c_void;

use anyhow::{Context, Result, bail};
use windows::Win32::Foundation::HWND;
use windows::Win32::Graphics::Direct3D::Fxc::D3DCompile;
use windows::Win32::Graphics::Direct3D::{
    D3D_DRIVER_TYPE_HARDWARE, D3D_FEATURE_LEVEL, D3D_FEATURE_LEVEL_10_0, D3D_FEATURE_LEVEL_10_1,
    D3D_FEATURE_LEVEL_11_0, D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST,
    D3D_PRIMITIVE_TOPOLOGY_TRIANGLESTRIP, ID3DBlob,
};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BIND_CONSTANT_BUFFER, D3D11_BIND_SHADER_RESOURCE, D3D11_BUFFER_DESC,
    D3D11_CPU_ACCESS_WRITE, D3D11_CREATE_DEVICE_FLAG, D3D11_FILTER_MIN_MAG_LINEAR_MIP_POINT,
    D3D11_MAP_WRITE_DISCARD, D3D11_MAPPED_SUBRESOURCE, D3D11_SAMPLER_DESC, D3D11_SDK_VERSION,
    D3D11_SUBRESOURCE_DATA, D3D11_TEXTURE_ADDRESS_CLAMP, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DYNAMIC,
    D3D11_VIEWPORT, D3D11CreateDeviceAndSwapChain, ID3D11Buffer, ID3D11Device, ID3D11DeviceContext,
    ID3D11PixelShader, ID3D11RenderTargetView, ID3D11SamplerState, ID3D11ShaderResourceView,
    ID3D11Texture2D, ID3D11VertexShader,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_R8_UNORM, DXGI_FORMAT_R8G8_UNORM,
    DXGI_FORMAT_UNKNOWN, DXGI_MODE_DESC, DXGI_RATIONAL, DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Dxgi::{
    DXGI_PRESENT, DXGI_PRESENT_ALLOW_TEARING, DXGI_SWAP_CHAIN_DESC,
    DXGI_SWAP_CHAIN_FLAG_ALLOW_TEARING, DXGI_SWAP_EFFECT, DXGI_SWAP_EFFECT_DISCARD,
    DXGI_SWAP_EFFECT_FLIP_DISCARD, DXGI_USAGE_RENDER_TARGET_OUTPUT, IDXGIDevice1, IDXGISwapChain,
};
use windows::core::{Interface, PCSTR};

use crate::cursor::CURSOR_TRIANGLES;
use crate::ffi::DecodedFrame;
use crate::geometry::Rect;

const AV_PIX_FMT_YUV420P: i32 = 0;
const AV_PIX_FMT_YUVJ420P: i32 = 12;
const AV_PIX_FMT_NV12: i32 = 23;

const SHADER_SOURCE: &str = r#"
Texture2D texY : register(t0);
Texture2D texU : register(t1);
Texture2D texV : register(t2);
SamplerState sam : register(s0);

struct VSOut {
    float4 pos : SV_Position;
    float2 uv : TEXCOORD0;
};

VSOut vs_main(uint id : SV_VertexID) {
    VSOut o;
    o.uv = float2((id << 1) & 2, id & 2);
    o.pos = float4(o.uv * float2(2.0, -2.0) + float2(-1.0, 1.0), 0.0, 1.0);
    return o;
}

float4 convert(float y, float u, float v) {
#ifdef FULL_RANGE
    y = y;
#else
    y = (y - 16.0 / 255.0) * (255.0 / 219.0);
#endif
    u -= 0.5;
    v -= 0.5;
    float r = y + 1.596027 * v;
    float g = y - 0.391762 * u - 0.812968 * v;
    float b = y + 2.017232 * u;
    return float4(saturate(float3(r, g, b)), 1.0);
}

float4 ps_yuv420(VSOut i) : SV_Target {
    return convert(texY.Sample(sam, i.uv).r,
                   texU.Sample(sam, i.uv).r,
                   texV.Sample(sam, i.uv).r);
}

float4 ps_nv12(VSOut i) : SV_Target {
    float2 uv = texU.Sample(sam, i.uv).rg;
    return convert(texY.Sample(sam, i.uv).r, uv.r, uv.g);
}

// Synthetic cursor overlay (UHID mouse on devices where the Android
// pointer stays invisible): 12 NDC vertices + a solid color, drawn
// after the picture in the same Present, so it costs one tiny draw
// and no extra frame of latency.
cbuffer Cursor : register(b0) {
    float4 cursor_pos[12];
    float4 cursor_color;
};

VSOut vs_cursor(uint id : SV_VertexID) {
    VSOut o;
    o.pos = cursor_pos[id];
    o.uv = float2(0.0, 0.0);
    return o;
}

float4 ps_cursor(VSOut i) : SV_Target {
    return cursor_color;
}
"#;

struct Planes {
    width: usize,
    height: usize,
    format: i32,
    textures: Vec<ID3D11Texture2D>,
    views: Vec<ID3D11ShaderResourceView>,
}

pub struct GpuRenderer {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    swap_chain: IDXGISwapChain,
    vertex_shader: ID3D11VertexShader,
    ps_yuv420: ID3D11PixelShader,
    ps_yuvj420: ID3D11PixelShader,
    ps_nv12: ID3D11PixelShader,
    vs_cursor: ID3D11VertexShader,
    ps_cursor: ID3D11PixelShader,
    cursor_buffer: ID3D11Buffer,
    sampler: ID3D11SamplerState,
    planes: Option<Planes>,
    client_width: u32,
    client_height: u32,
    vsync: bool,
    tearing: bool,
}

impl GpuRenderer {
    /// `hwnd` is the raw window handle from the windows-sys window code.
    pub fn new(hwnd: *mut c_void, width: u32, height: u32, vsync: bool) -> Result<Self> {
        let width = width.max(1);
        let height = height.max(1);
        // Flip-model first (lowest latency); old drivers/OS fall back to
        // the classic discard model. Without vsync, also ask for the
        // tearing flag: Present(0) on a flip chain is otherwise still
        // paced by the desktop compositor, so --no-vsync would not
        // actually remove the vsync wait.
        let tearing_flags = if vsync {
            0
        } else {
            DXGI_SWAP_CHAIN_FLAG_ALLOW_TEARING.0 as u32
        };
        let mut tearing = !vsync;
        let (device, context, swap_chain) = create_device(
            hwnd,
            width,
            height,
            DXGI_SWAP_EFFECT_FLIP_DISCARD,
            tearing_flags,
        )
        .or_else(|tearing_err| {
            tearing = false;
            create_device(hwnd, width, height, DXGI_SWAP_EFFECT_FLIP_DISCARD, 0).map_err(
                |flip_err| {
                    anyhow::anyhow!("flip swap chain failed ({tearing_err:#} / {flip_err:#})")
                },
            )
        })
        .or_else(|flip_err| {
            create_device(hwnd, width, height, DXGI_SWAP_EFFECT_DISCARD, 0).map_err(|discard_err| {
                anyhow::anyhow!(
                    "flip swap chain failed ({flip_err:#}); discard also failed ({discard_err:#})"
                )
            })
        })?;

        // Never let DXGI queue more than one frame ahead of the display.
        if let Ok(dxgi_device) = device.cast::<IDXGIDevice1>() {
            let _ = unsafe { dxgi_device.SetMaximumFrameLatency(1) };
        }

        let vertex_shader = compile_vertex_shader(&device)?;
        let ps_yuv420 = compile_pixel_shader(&device, "ps_yuv420", false)?;
        let ps_yuvj420 = compile_pixel_shader(&device, "ps_yuv420", true)?;
        let ps_nv12 = compile_pixel_shader(&device, "ps_nv12", false)?;
        let vs_cursor = compile_vertex_shader_entry(&device, "vs_cursor")?;
        let ps_cursor = compile_pixel_shader(&device, "ps_cursor", false)?;
        let cursor_buffer = create_cursor_buffer(&device)?;

        let sampler_desc = D3D11_SAMPLER_DESC {
            Filter: D3D11_FILTER_MIN_MAG_LINEAR_MIP_POINT,
            AddressU: D3D11_TEXTURE_ADDRESS_CLAMP,
            AddressV: D3D11_TEXTURE_ADDRESS_CLAMP,
            AddressW: D3D11_TEXTURE_ADDRESS_CLAMP,
            ..Default::default()
        };
        let mut sampler = None;
        unsafe { device.CreateSamplerState(&sampler_desc, Some(&mut sampler)) }
            .context("CreateSamplerState failed")?;
        let sampler = sampler.context("CreateSamplerState returned no sampler")?;

        let renderer = Self {
            device,
            context,
            swap_chain,
            vertex_shader,
            ps_yuv420,
            ps_yuvj420,
            ps_nv12,
            vs_cursor,
            ps_cursor,
            cursor_buffer,
            sampler,
            planes: None,
            client_width: width,
            client_height: height,
            vsync,
            tearing,
        };
        Ok(renderer)
    }

    /// Render target for the *current* back buffer. With the flip model
    /// the back buffer rotates after every Present, so caching this view
    /// across frames would render into a stale buffer; recreate it per
    /// frame (cheap) and drop it before the next Present/resize.
    fn current_render_target(&self) -> Result<ID3D11RenderTargetView> {
        let back_buffer: ID3D11Texture2D =
            unsafe { self.swap_chain.GetBuffer(0) }.context("swap chain GetBuffer failed")?;
        let mut rtv = None;
        unsafe {
            self.device
                .CreateRenderTargetView(&back_buffer, None, Some(&mut rtv))
        }
        .context("CreateRenderTargetView failed")?;
        rtv.context("no render target view")
    }

    /// Resize the swap chain to the new client size. Cheap no-op when the
    /// size did not change; called from the UI loop.
    pub fn resize(&mut self, width: u32, height: u32) -> Result<()> {
        let width = width.max(1);
        let height = height.max(1);
        if width == self.client_width && height == self.client_height {
            return Ok(());
        }
        unsafe {
            // Nothing may reference the back buffers during ResizeBuffers.
            self.context.OMSetRenderTargets(None, None);
            self.swap_chain
                .ResizeBuffers(0, width, height, DXGI_FORMAT_UNKNOWN, Default::default())
        }
        .context("ResizeBuffers failed")?;
        self.client_width = width;
        self.client_height = height;
        Ok(())
    }

    fn ensure_planes(&mut self, frame: &DecodedFrame) -> Result<()> {
        let matches = self.planes.as_ref().is_some_and(|planes| {
            planes.width == frame.width
                && planes.height == frame.height
                && planes.format == frame.format
        });
        if matches {
            return Ok(());
        }

        let chroma_width = frame.width.div_ceil(2);
        let chroma_height = frame.height.div_ceil(2);
        let specs: Vec<(usize, usize, DXGI_FORMAT)> = match frame.format {
            AV_PIX_FMT_YUV420P | AV_PIX_FMT_YUVJ420P => vec![
                (frame.width, frame.height, DXGI_FORMAT_R8_UNORM),
                (chroma_width, chroma_height, DXGI_FORMAT_R8_UNORM),
                (chroma_width, chroma_height, DXGI_FORMAT_R8_UNORM),
            ],
            AV_PIX_FMT_NV12 => vec![
                (frame.width, frame.height, DXGI_FORMAT_R8_UNORM),
                (chroma_width, chroma_height, DXGI_FORMAT_R8G8_UNORM),
            ],
            other => bail!("unsupported decoded pixel format {other} for GPU renderer"),
        };

        let mut textures = Vec::new();
        let mut views = Vec::new();
        for (plane_width, plane_height, format) in specs {
            let desc = D3D11_TEXTURE2D_DESC {
                Width: plane_width as u32,
                Height: plane_height as u32,
                MipLevels: 1,
                ArraySize: 1,
                Format: format,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                Usage: D3D11_USAGE_DYNAMIC,
                BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
                CPUAccessFlags: D3D11_CPU_ACCESS_WRITE.0 as u32,
                MiscFlags: 0,
            };
            let mut texture = None;
            unsafe {
                self.device.CreateTexture2D(
                    &desc,
                    None::<*const D3D11_SUBRESOURCE_DATA>,
                    Some(&mut texture),
                )
            }
            .context("CreateTexture2D failed")?;
            let texture = texture.context("no plane texture")?;
            let mut view = None;
            unsafe {
                self.device
                    .CreateShaderResourceView(&texture, None, Some(&mut view))
            }
            .context("CreateShaderResourceView failed")?;
            textures.push(texture);
            views.push(view.context("no shader resource view")?);
        }

        self.planes = Some(Planes {
            width: frame.width,
            height: frame.height,
            format: frame.format,
            textures,
            views,
        });
        Ok(())
    }

    fn upload(&mut self, frame: &DecodedFrame) -> Result<()> {
        self.ensure_planes(frame)?;
        let planes = self.planes.as_ref().expect("planes ensured");
        for (index, texture) in planes.textures.iter().enumerate() {
            let data = frame
                .planes
                .get(index)
                .with_context(|| format!("decoded plane {index} missing"))?;
            let row_bytes = frame.linesizes.get(index).copied().unwrap_or(0);
            if row_bytes == 0 || data.len() < row_bytes {
                bail!("decoded plane {index} is truncated");
            }
            let rows = data.len() / row_bytes;
            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            unsafe {
                self.context
                    .Map(texture, 0, D3D11_MAP_WRITE_DISCARD, 0, Some(&mut mapped))
            }
            .with_context(|| format!("Map of plane {index} failed"))?;
            let dst_pitch = mapped.RowPitch as usize;
            for row in 0..rows {
                unsafe {
                    std::ptr::copy_nonoverlapping(
                        data.as_ptr().add(row * row_bytes),
                        (mapped.pData as *mut u8).add(row * dst_pitch),
                        row_bytes,
                    );
                }
            }
            unsafe { self.context.Unmap(texture, 0) };
        }
        Ok(())
    }

    /// Upload and present one frame inside `rect` (the letterboxed picture
    /// area); the rest of the window is cleared black.
    pub fn present(
        &mut self,
        frame: &DecodedFrame,
        rect: Rect,
        cursor: Option<(i32, i32)>,
    ) -> Result<()> {
        self.upload(frame)?;
        let render_target = self.current_render_target()?;
        let planes = self.planes.as_ref().expect("planes ensured");

        unsafe {
            let targets = [Some(render_target.clone())];
            self.context.OMSetRenderTargets(Some(&targets), None);
            self.context
                .ClearRenderTargetView(&render_target, &[0.0, 0.0, 0.0, 1.0]);

            let viewport = D3D11_VIEWPORT {
                TopLeftX: rect.x as f32,
                TopLeftY: rect.y as f32,
                Width: rect.width as f32,
                Height: rect.height as f32,
                MinDepth: 0.0,
                MaxDepth: 1.0,
            };
            self.context.RSSetViewports(Some(&[viewport]));

            self.context.VSSetShader(&self.vertex_shader, None);
            let pixel_shader = match frame.format {
                AV_PIX_FMT_YUVJ420P => &self.ps_yuvj420,
                AV_PIX_FMT_NV12 => &self.ps_nv12,
                _ => &self.ps_yuv420,
            };
            self.context.PSSetShader(pixel_shader, None);

            let mut views: Vec<Option<ID3D11ShaderResourceView>> =
                planes.views.iter().cloned().map(Some).collect();
            while views.len() < 3 {
                views.push(None);
            }
            self.context.PSSetShaderResources(0, Some(&views));
            self.context
                .PSSetSamplers(0, Some(&[Some(self.sampler.clone())]));
            self.context
                .IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLESTRIP);
            self.context.Draw(4, 0);

            // Unbind before the next Map of the same textures.
            let empty: Vec<Option<ID3D11ShaderResourceView>> = vec![None, None, None];
            self.context.PSSetShaderResources(0, Some(&empty));

            if let Some((cx, cy)) = cursor {
                self.draw_cursor(cx, cy);
            }
        }

        unsafe { self.context.OMSetRenderTargets(None, None) };
        drop(render_target);
        let sync_interval = u32::from(self.vsync);
        let present_flags = if !self.vsync && self.tearing {
            DXGI_PRESENT_ALLOW_TEARING
        } else {
            DXGI_PRESENT(0)
        };
        let status = unsafe { self.swap_chain.Present(sync_interval, present_flags) };
        if status.is_err() {
            bail!("Present failed: {status:?} (device lost?)");
        }
        Ok(())
    }
}

impl GpuRenderer {
    /// Draw the synthetic arrow with its tip at window (`cx`, `cy`):
    /// black outline pass scaled about the tip, then white fill.
    /// Caller has the render target bound; viewport becomes the full
    /// client area (the picture pass already finished).
    unsafe fn draw_cursor(&self, cx: i32, cy: i32) {
        let width = self.client_width.max(1) as f32;
        let height = self.client_height.max(1) as f32;
        // Slightly larger on tall windows so it stays visible when
        // the picture is scaled up.
        let scale = (height / 800.0).clamp(0.9, 1.6);
        unsafe {
            let viewport = D3D11_VIEWPORT {
                TopLeftX: 0.0,
                TopLeftY: 0.0,
                Width: width,
                Height: height,
                MinDepth: 0.0,
                MaxDepth: 1.0,
            };
            self.context.RSSetViewports(Some(&[viewport]));
            self.context.VSSetShader(&self.vs_cursor, None);
            self.context.PSSetShader(&self.ps_cursor, None);
            self.context
                .VSSetConstantBuffers(0, Some(&[Some(self.cursor_buffer.clone())]));
            self.context
                .PSSetConstantBuffers(0, Some(&[Some(self.cursor_buffer.clone())]));
            self.context
                .IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
            for (pass_scale, color) in [
                (scale * 1.3, [0.0f32, 0.0, 0.0, 1.0]),
                (scale, [1.0f32, 1.0, 1.0, 1.0]),
            ] {
                let mut data = [0f32; 12 * 4 + 4];
                for (i, (px, py)) in CURSOR_TRIANGLES.iter().enumerate() {
                    let x = cx as f32 + px * pass_scale;
                    let y = cy as f32 + py * pass_scale;
                    data[i * 4] = 2.0 * x / width - 1.0;
                    data[i * 4 + 1] = 1.0 - 2.0 * y / height;
                    data[i * 4 + 3] = 1.0;
                }
                data[12 * 4..].copy_from_slice(&color);
                let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
                if self
                    .context
                    .Map(
                        &self.cursor_buffer,
                        0,
                        D3D11_MAP_WRITE_DISCARD,
                        0,
                        Some(&mut mapped),
                    )
                    .is_ok()
                {
                    std::ptr::copy_nonoverlapping(
                        data.as_ptr(),
                        mapped.pData as *mut f32,
                        data.len(),
                    );
                    self.context.Unmap(&self.cursor_buffer, 0);
                    self.context.Draw(12, 0);
                }
            }
        }
    }
}

fn create_cursor_buffer(device: &ID3D11Device) -> Result<ID3D11Buffer> {
    let desc = D3D11_BUFFER_DESC {
        ByteWidth: (12 * 16 + 16) as u32,
        Usage: D3D11_USAGE_DYNAMIC,
        BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32,
        CPUAccessFlags: D3D11_CPU_ACCESS_WRITE.0 as u32,
        MiscFlags: 0,
        StructureByteStride: 0,
    };
    let mut buffer = None;
    unsafe { device.CreateBuffer(&desc, None, Some(&mut buffer)) }
        .context("CreateBuffer (cursor) failed")?;
    buffer.context("no cursor constant buffer")
}

fn create_device(
    hwnd: *mut c_void,
    width: u32,
    height: u32,
    swap_effect: DXGI_SWAP_EFFECT,
    flags: u32,
) -> Result<(ID3D11Device, ID3D11DeviceContext, IDXGISwapChain)> {
    let desc = DXGI_SWAP_CHAIN_DESC {
        BufferDesc: DXGI_MODE_DESC {
            Width: width,
            Height: height,
            RefreshRate: DXGI_RATIONAL {
                Numerator: 0,
                Denominator: 0,
            },
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            ..Default::default()
        },
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
        BufferCount: 2,
        OutputWindow: HWND(hwnd),
        Windowed: true.into(),
        SwapEffect: swap_effect,
        Flags: flags,
    };
    let feature_levels = [
        D3D_FEATURE_LEVEL_11_0,
        D3D_FEATURE_LEVEL_10_1,
        D3D_FEATURE_LEVEL_10_0,
    ];
    let mut swap_chain = None;
    let mut device = None;
    let mut context = None;
    let mut level = D3D_FEATURE_LEVEL(0);
    unsafe {
        D3D11CreateDeviceAndSwapChain(
            None,
            D3D_DRIVER_TYPE_HARDWARE,
            Default::default(),
            D3D11_CREATE_DEVICE_FLAG(0),
            Some(&feature_levels),
            D3D11_SDK_VERSION,
            Some(&desc),
            Some(&mut swap_chain),
            Some(&mut device),
            Some(&mut level),
            Some(&mut context),
        )
    }
    .context("D3D11CreateDeviceAndSwapChain failed")?;
    Ok((
        device.context("no D3D11 device")?,
        context.context("no D3D11 context")?,
        swap_chain.context("no swap chain")?,
    ))
}

fn compile_shader(entry: &str, target: &str, full_range: bool) -> Result<ID3DBlob> {
    use windows::Win32::Graphics::Direct3D::D3D_SHADER_MACRO;

    let entry_c = std::ffi::CString::new(entry).expect("entry name");
    let target_c = std::ffi::CString::new(target).expect("target name");
    let mut defines = Vec::new();
    if full_range {
        defines.push(D3D_SHADER_MACRO {
            Name: PCSTR(c"FULL_RANGE".as_ptr() as *const u8),
            Definition: PCSTR(c"1".as_ptr() as *const u8),
        });
    }
    defines.push(D3D_SHADER_MACRO {
        Name: PCSTR::null(),
        Definition: PCSTR::null(),
    });
    let defines_ptr = Some(defines.as_ptr());

    let mut code = None;
    let mut errors = None;
    let result = unsafe {
        D3DCompile(
            SHADER_SOURCE.as_ptr() as *const c_void,
            SHADER_SOURCE.len(),
            PCSTR(c"rustdroid-yuv".as_ptr() as *const u8),
            defines_ptr,
            None,
            PCSTR(entry_c.as_ptr() as *const u8),
            PCSTR(target_c.as_ptr() as *const u8),
            0,
            0,
            &mut code,
            Some(&mut errors),
        )
    };
    if let Err(err) = result {
        let detail = errors
            .as_ref()
            .map(|blob| blob_text(blob))
            .unwrap_or_default();
        bail!("shader {entry} compile failed: {err} {detail}");
    }
    code.context("shader compile returned no bytecode")
}

fn blob_text(blob: &ID3DBlob) -> String {
    unsafe {
        let ptr = blob.GetBufferPointer() as *const u8;
        let len = blob.GetBufferSize();
        if ptr.is_null() || len == 0 {
            return String::new();
        }
        String::from_utf8_lossy(std::slice::from_raw_parts(ptr, len)).into_owned()
    }
}

fn compile_vertex_shader(device: &ID3D11Device) -> Result<ID3D11VertexShader> {
    compile_vertex_shader_entry(device, "vs_main")
}

fn compile_vertex_shader_entry(device: &ID3D11Device, entry: &str) -> Result<ID3D11VertexShader> {
    let blob = compile_shader(entry, "vs_4_0", false)?;
    let bytecode = unsafe {
        std::slice::from_raw_parts(blob.GetBufferPointer() as *const u8, blob.GetBufferSize())
    };
    let mut shader = None;
    unsafe { device.CreateVertexShader(bytecode, None, Some(&mut shader)) }
        .context("CreateVertexShader failed")?;
    shader.context("no vertex shader")
}

fn compile_pixel_shader(
    device: &ID3D11Device,
    entry: &str,
    full_range: bool,
) -> Result<ID3D11PixelShader> {
    let blob = compile_shader(entry, "ps_4_0", full_range)?;
    let bytecode = unsafe {
        std::slice::from_raw_parts(blob.GetBufferPointer() as *const u8, blob.GetBufferSize())
    };
    let mut shader = None;
    unsafe { device.CreatePixelShader(bytecode, None, Some(&mut shader)) }
        .context("CreatePixelShader failed")?;
    shader.context("no pixel shader")
}
