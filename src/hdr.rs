//! HDR monitors: whether one shows HDR, its SDR white level, and the tone mapping that turns its
//! 16-bit float (scRGB) picture into the SDR picture clips and screenshots record. An SDR
//! monitor never comes here: its 8-bit picture is recorded as it is.
//!
//! A shoulder starts just below SDR white to leave room for highlight detail. Scaling the
//! channels together keeps their hue, then bright highlights gradually lose saturation.

use std::sync::OnceLock;

use windows::Win32::Graphics::Direct3D::Fxc::D3DCompile;
use windows::Win32::Graphics::Direct3D::{D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST, ID3DBlob};
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020, DXGI_FORMAT_B8G8R8A8_UNORM,
};
use windows::Win32::Graphics::Dxgi::{CreateDXGIFactory1, IDXGIFactory1, IDXGIOutput6};
use windows::Win32::Graphics::Gdi::{GetMonitorInfoW, HMONITOR, MONITORINFO, MONITORINFOEXW};
use windows::core::{Interface, PCSTR, s};
use windows_sys::Win32::Devices::Display::{
    DISPLAYCONFIG_DEVICE_INFO_GET_SDR_WHITE_LEVEL, DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME,
    DISPLAYCONFIG_DEVICE_INFO_HEADER, DISPLAYCONFIG_SDR_WHITE_LEVEL,
    DISPLAYCONFIG_SOURCE_DEVICE_NAME, DisplayConfigGetDeviceInfo, GetDisplayConfigBufferSizes,
    QDC_ONLY_ACTIVE_PATHS, QueryDisplayConfig,
};

use crate::capture::{Gpu, texture};

const KNEE: f32 = 0.875;

/// The tone curve on linear BT.709 light where 1.0 is SDR white: the reference the shader's
/// tests check it against.
#[cfg(test)]
pub fn tone([r, g, b]: [f32; 3]) -> [f32; 3] {
    let c = [r.max(0.0), g.max(0.0), b.max(0.0)];
    let m = c[0].max(c[1]).max(c[2]);
    if m <= KNEE {
        return c;
    }
    let headroom = 1.0 - KNEE;
    let peak = 1.0 - headroom * headroom / (headroom + m - KNEE);
    let fade = 1.0 - 1.0 / m.max(1.0);
    c.map(|v| peak * (v / m + (1.0 - v / m) * fade))
}

/// sRGB's transfer function, linear light to the encoded value.
#[cfg(test)]
pub fn srgb(c: f32) -> f32 {
    if c <= 0.003_130_8 {
        12.92 * c
    } else {
        1.055 * c.powf(1.0 / 2.4) - 0.055
    }
}

const SHADER: &str = r"
cbuffer Constants : register(b0) { float white; };
Texture2D<float4> frame : register(t0);

float4 vs(uint id : SV_VertexID) : SV_Position {
    float2 uv = float2((id << 1) & 2, id & 2);
    return float4(uv * float2(2, -2) + float2(-1, 1), 0, 1);
}

float4 ps(float4 pos : SV_Position) : SV_Target {
    float3 c = max(frame.Load(int3(pos.xy, 0)).rgb / white, 0);
    float m = max(c.r, max(c.g, c.b));
    if (m > KNEE) {
        float headroom = 1 - KNEE;
        float peak = 1 - headroom * headroom / (headroom + m - KNEE);
        float fade = 1 - 1 / max(m, 1);
        c = peak * lerp(c / m, 1, fade);
    }
    c = c <= 0.0031308 ? 12.92 * c : 1.055 * pow(c, 1 / 2.4) - 0.055;
    return float4(c, 1);
}
";

/// The vertex and pixel shaders' bytecode.
type Shaders = (Vec<u8>, Vec<u8>);

/// The shaders, compiled once per process.
fn shaders() -> Result<&'static Shaders, String> {
    static CODE: OnceLock<Result<Shaders, String>> = OnceLock::new();
    CODE.get_or_init(|| {
        let source = SHADER.replace("KNEE", &KNEE.to_string());
        Ok((
            compile(&source, s!("vs"), s!("vs_4_0"))?,
            compile(&source, s!("ps"), s!("ps_4_0"))?,
        ))
    })
    .as_ref()
    .map_err(Clone::clone)
}

fn compile(source: &str, entry: PCSTR, target: PCSTR) -> Result<Vec<u8>, String> {
    let (mut code, mut errors): (Option<ID3DBlob>, Option<ID3DBlob>) = (None, None);
    let blob = |b: &ID3DBlob| unsafe {
        std::slice::from_raw_parts(b.GetBufferPointer() as *const u8, b.GetBufferSize()).to_vec()
    };
    let result = unsafe {
        D3DCompile(
            source.as_ptr().cast(),
            source.len(),
            None,
            None,
            None,
            entry,
            target,
            0,
            0,
            &mut code,
            Some(&mut errors),
        )
    };
    match (result, code) {
        (Ok(()), Some(code)) => Ok(blob(&code)),
        (r, _) => Err(format!(
            "shader: {r:?} {}",
            errors.map_or(String::new(), |e| String::from_utf8_lossy(&blob(&e))
                .into_owned())
        )),
    }
}

/// The GPU pass: a 16-bit float frame in, an sRGB BGRA picture of the same size out.
pub struct Tonemap {
    device: ID3D11Device,
    ctx: ID3D11DeviceContext,
    multithread: ID3D11Multithread,
    vs: ID3D11VertexShader,
    ps: ID3D11PixelShader,
    constants: ID3D11Buffer,
    /// A copy of the frame, for a capture texture shaders cannot read.
    copy: Option<ID3D11Texture2D>,
    out: Option<(ID3D11Texture2D, ID3D11RenderTargetView)>,
}

// The device is multithread-protected; one capture callback at a time uses this.
unsafe impl Send for Tonemap {}

fn e(what: &str) -> impl Fn(windows::core::Error) -> String + '_ {
    move |err| format!("{what}: {err}")
}

impl Tonemap {
    /// `white`: SDR white in scRGB units (1.0 = 80 nits), from `sdr_white`.
    pub fn new(gpu: &Gpu, white: f32) -> Result<Self, String> {
        let (vs_code, ps_code) = shaders()?;
        let (mut vs, mut ps, mut constants) = (None, None, None);
        unsafe {
            gpu.device
                .CreateVertexShader(vs_code, None, Some(&mut vs))
                .map_err(e("vertex shader"))?;
            gpu.device
                .CreatePixelShader(ps_code, None, Some(&mut ps))
                .map_err(e("pixel shader"))?;
            let values = [white.max(0.01), 0.0, 0.0, 0.0];
            gpu.device
                .CreateBuffer(
                    &D3D11_BUFFER_DESC {
                        ByteWidth: 16,
                        Usage: D3D11_USAGE_IMMUTABLE,
                        BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32,
                        ..Default::default()
                    },
                    Some(&D3D11_SUBRESOURCE_DATA {
                        pSysMem: values.as_ptr().cast(),
                        ..Default::default()
                    }),
                    Some(&mut constants),
                )
                .map_err(e("constants"))?;
        }
        Ok(Self {
            device: gpu.device.clone(),
            ctx: gpu.ctx.clone(),
            multithread: gpu.device.cast().map_err(e("multithread protection"))?,
            vs: vs.ok_or("no vertex shader")?,
            ps: ps.ok_or("no pixel shader")?,
            constants: constants.ok_or("no constants")?,
            copy: None,
            out: None,
        })
    }

    /// Tone-maps all of `src` into the returned texture, which the next call reuses.
    pub fn run(&mut self, src: &ID3D11Texture2D) -> Result<&ID3D11Texture2D, String> {
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        unsafe { src.GetDesc(&mut desc) };
        let size = |t: &ID3D11Texture2D| {
            let mut d = D3D11_TEXTURE2D_DESC::default();
            unsafe { t.GetDesc(&mut d) };
            (d.Width, d.Height)
        };
        if self
            .out
            .as_ref()
            .is_none_or(|(t, _)| size(t) != (desc.Width, desc.Height))
        {
            let t = texture(
                &self.device,
                desc.Width,
                desc.Height,
                DXGI_FORMAT_B8G8R8A8_UNORM,
                D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0,
            )?;
            let mut rtv = None;
            unsafe { self.device.CreateRenderTargetView(&t, None, Some(&mut rtv)) }
                .map_err(e("render target"))?;
            self.out = Some((t, rtv.ok_or("no render target")?));
        }
        let input = if desc.BindFlags & D3D11_BIND_SHADER_RESOURCE.0 as u32 != 0 {
            src.clone()
        } else {
            if self
                .copy
                .as_ref()
                .is_none_or(|t| size(t) != (desc.Width, desc.Height))
            {
                self.copy = Some(texture(
                    &self.device,
                    desc.Width,
                    desc.Height,
                    desc.Format,
                    D3D11_BIND_SHADER_RESOURCE.0,
                )?);
            }
            let copy = self.copy.clone().unwrap();
            unsafe { self.ctx.CopyResource(&copy, src) };
            copy
        };
        let (out, rtv) = self.out.as_ref().unwrap();
        unsafe {
            let mut srv = None;
            self.device
                .CreateShaderResourceView(&input, None, Some(&mut srv))
                .map_err(e("frame view"))?;
            let ctx = &self.ctx;
            // A screenshot and the recording can draw on the same immediate context.
            self.multithread.Enter();
            ctx.IASetPrimitiveTopology(D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
            ctx.IASetInputLayout(None);
            ctx.VSSetShader(&self.vs, None);
            ctx.PSSetShader(&self.ps, None);
            ctx.PSSetShaderResources(0, Some(&[srv]));
            ctx.PSSetConstantBuffers(0, Some(&[Some(self.constants.clone())]));
            ctx.RSSetViewports(Some(&[D3D11_VIEWPORT {
                Width: desc.Width as f32,
                Height: desc.Height as f32,
                MaxDepth: 1.0,
                ..Default::default()
            }]));
            ctx.OMSetRenderTargets(Some(&[Some(rtv.clone())]), None);
            ctx.Draw(3, 0);
            // Unbound, so the converter and screenshots may read the picture.
            ctx.OMSetRenderTargets(None, None);
            ctx.PSSetShaderResources(0, Some(&[None]));
            self.multithread.Leave();
        }
        Ok(out)
    }
}

/// The monitor's GDI name (\\.\DISPLAY1), as display configuration knows it.
fn gdi_name(monitor: HMONITOR) -> Option<[u16; 32]> {
    let mut info = MONITORINFOEXW::default();
    info.monitorInfo.cbSize = size_of::<MONITORINFOEXW>() as u32;
    unsafe { GetMonitorInfoW(monitor, &mut info.monitorInfo as *mut MONITORINFO) }
        .ok()
        .ok()?;
    Some(info.szDevice)
}

/// True when Windows drives `monitor` in HDR.
fn hdr_on(monitor: HMONITOR) -> bool {
    let Ok(factory) = (unsafe { CreateDXGIFactory1::<IDXGIFactory1>() }) else {
        return false;
    };
    (0..)
        .map_while(|i| unsafe { factory.EnumAdapters1(i) }.ok())
        .flat_map(|a| (0..).map_while(move |i| unsafe { a.EnumOutputs(i) }.ok()))
        .filter_map(|o| unsafe { o.cast::<IDXGIOutput6>().ok()?.GetDesc1().ok() })
        .any(|d| d.Monitor == monitor && d.ColorSpace == DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020)
}

/// For a monitor Windows drives in HDR, the brightness it gives SDR white (the "SDR content
/// brightness" setting) in scRGB units, where 1.0 is 80 nits.
pub fn sdr_white(monitor: HMONITOR) -> Option<f32> {
    hdr_on(monitor).then(|| query_white(monitor).unwrap_or(1.0))
}

fn query_white(monitor: HMONITOR) -> Option<f32> {
    let name = gdi_name(monitor)?;
    unsafe {
        let (mut paths, mut modes) = (0u32, 0u32);
        if GetDisplayConfigBufferSizes(QDC_ONLY_ACTIVE_PATHS, &mut paths, &mut modes) != 0 {
            return None;
        }
        let mut path_list = vec![std::mem::zeroed(); paths as usize];
        let mut mode_list = vec![std::mem::zeroed(); modes as usize];
        if QueryDisplayConfig(
            QDC_ONLY_ACTIVE_PATHS,
            &mut paths,
            path_list.as_mut_ptr(),
            &mut modes,
            mode_list.as_mut_ptr(),
            std::ptr::null_mut(),
        ) != 0
        {
            return None;
        }
        path_list.truncate(paths as usize);
        path_list.iter().find_map(|p| {
            let mut source = DISPLAYCONFIG_SOURCE_DEVICE_NAME {
                header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
                    r#type: DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME,
                    size: size_of::<DISPLAYCONFIG_SOURCE_DEVICE_NAME>() as u32,
                    adapterId: p.sourceInfo.adapterId,
                    id: p.sourceInfo.id,
                },
                ..std::mem::zeroed()
            };
            if DisplayConfigGetDeviceInfo(&mut source.header) != 0
                || source.viewGdiDeviceName != name
            {
                return None;
            }
            let mut white = DISPLAYCONFIG_SDR_WHITE_LEVEL {
                header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
                    r#type: DISPLAYCONFIG_DEVICE_INFO_GET_SDR_WHITE_LEVEL,
                    size: size_of::<DISPLAYCONFIG_SDR_WHITE_LEVEL>() as u32,
                    adapterId: p.targetInfo.adapterId,
                    id: p.targetInfo.id,
                },
                SDRWhiteLevel: 0,
            };
            (DisplayConfigGetDeviceInfo(&mut white.header) == 0 && white.SDRWhiteLevel > 0)
                .then(|| white.SDRWhiteLevel as f32 / 1000.0)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_hdr_shoulder_keeps_neutral_highlight_detail() {
        let white = tone([1.0; 3])[0];
        let bright = tone([2.0; 3])[0];
        let brightest = tone([4.0; 3])[0];
        assert!(white < bright && bright < brightest && brightest < 1.0);
    }

    #[test]
    fn the_shoulder_joins_the_unchanged_midtone_curve() {
        for c in [
            [0.5, 0.2, KNEE],
            [0.0, 0.0, 0.0],
            [0.8, 0.3, 0.0],
            [0.01, 0.75, 0.5],
        ] {
            assert_eq!(tone(c), c);
        }
        let step = 0.001;
        let slope = (tone([KNEE + step; 3])[0] - KNEE) / step;
        assert!((slope - 1.0).abs() < 0.01);
        // scRGB has negative values for colours outside BT.709; they clamp to its edge.
        assert_eq!(tone([-0.1, 0.5, 0.2]), [0.0, 0.5, 0.2]);
        assert_eq!((srgb(1.0) * 255.0).round(), 255.0);
        assert_eq!((srgb(0.5) * 255.0).round(), 188.0);
    }

    #[test]
    fn highlights_fade_to_white_smoothly_and_keep_their_hue() {
        let mut last = tone([0.0, 0.0, 0.0]);
        // A bright orange from black to 50 times SDR white, in small steps.
        for i in 1..=5000 {
            let k = i as f32 / 100.0;
            let now = tone([k, 0.6 * k, 0.1 * k]);
            for ch in 0..3 {
                assert!(
                    now[ch] >= last[ch] - 1e-6,
                    "monotonic at {k}: {last:?} -> {now:?}"
                );
                assert!(now[ch] <= 1.0, "never above white at {k}");
            }
            // Red stays the strongest and blue the weakest: still orange, never yellow.
            assert!(now[0] >= now[1] && now[1] >= now[2]);
            last = now;
        }
        // Continuous at white, nearly white far above.
        let just_above = tone([1.001, 0.6, 0.1]);
        assert!((just_above[1] - tone([1.0, 0.6, 0.1])[1]).abs() < 0.001);
        assert!((tone([2.0, 0.0, 0.0])[1] - 0.5).abs() < 0.01);
        assert!(tone([100.0, 0.0, 0.0])[1] > 0.98);
    }

    /// The shader against `tone` and `srgb`, on each GPU, from a synthetic 16-bit float frame.
    /// `cargo test --release smoke -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn smoke_tonemap_on_the_gpu_matches_the_reference() {
        use crate::capture::{adapters, read_back, staging_copy};
        use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_R16G16B16A16_FLOAT;
        // Half floats and their values: 0, 0.25, 0.5, 1, 2, 4, 8, 16.
        let halves = [
            0x0000u16, 0x3400, 0x3800, 0x3C00, 0x4000, 0x4400, 0x4800, 0x4C00,
        ];
        let value = |h: u16| {
            [0.0, 0.25, 0.5, 1.0, 2.0, 4.0, 8.0, 16.0][halves.iter().position(|&x| x == h).unwrap()]
        };
        let pixels: [[u16; 3]; 8] = [
            [0x0000, 0x0000, 0x0000],
            [0x3400, 0x3400, 0x3400],
            [0x3800, 0x3400, 0x0000],
            [0x3C00, 0x3C00, 0x3C00],
            [0x4000, 0x3C00, 0x3800],
            [0x4400, 0x4400, 0x4400],
            [0x4800, 0x4400, 0x3800],
            [0x4C00, 0x0000, 0x0000],
        ];
        let data: Vec<u16> = pixels
            .iter()
            .flat_map(|p| [p[0], p[1], p[2], 0x3C00])
            .collect();
        // SDR white at 160 nits, so 2.0 in scRGB.
        let white = 2.0;
        for name in adapters() {
            let gpu = Gpu::new(&name).unwrap();
            let src = texture(&gpu.device, 8, 1, DXGI_FORMAT_R16G16B16A16_FLOAT, 0).unwrap();
            unsafe {
                gpu.ctx
                    .UpdateSubresource(&src, 0, None, data.as_ptr().cast(), 64, 0)
            };
            let mut t = Tonemap::new(&gpu, white).unwrap();
            let out = t.run(&src).unwrap().clone();
            let (bgra, ..) = read_back(&gpu, &staging_copy(&gpu, &out).unwrap()).unwrap();
            for (i, p) in pixels.iter().enumerate() {
                let want = tone(p.map(|h| value(h) / white)).map(|c| (srgb(c) * 255.0).round());
                let got = [bgra[i * 4 + 2], bgra[i * 4 + 1], bgra[i * 4]].map(f32::from);
                for ch in 0..3 {
                    assert!(
                        (got[ch] - want[ch]).abs() <= 1.0,
                        "{name} pixel {i}: {got:?} vs {want:?}"
                    );
                }
            }
            println!("{name}: tone mapping matches the reference");
        }
    }
}
