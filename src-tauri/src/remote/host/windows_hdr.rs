//! Windows side of `hdr.rs`: finding out that a display is in HDR, the white
//! of its SDR programs, and the shader that makes the SDR picture from its
//! FP16 desktop. All of it on the graphics card, and none of it when the
//! display is SDR.

use super::hdr;
use std::ffi::c_void;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::time::Duration;
use windows::core::{s, Interface, PCSTR};
use windows::Win32::Foundation::E_POINTER;
use windows::Win32::Graphics::Direct3D::Fxc::{D3DCompile, D3DCOMPILE_OPTIMIZATION_LEVEL3};
use windows::Win32::Graphics::Direct3D::{ID3DInclude, D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST};
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::*;

type Win<T> = windows::core::Result<T>;

/// The factor that brings SDR white to 1.0, if the display of this monitor
/// handle is in HDR; None for an SDR display or when that cannot be told.
pub fn hdr_scale(monitor: *mut c_void) -> Option<f32> {
    let (name, space) = output_of(monitor)?;
    hdr::is_hdr_colour_space(space).then(|| hdr::white_scale(white_level(&name).unwrap_or(0)))
}

/// The GDI name and colour space of the output on that monitor.
fn output_of(monitor: *mut c_void) -> Option<([u16; 32], i32)> {
    // SAFETY: plain COM calls; every out value is checked by the bindings.
    unsafe {
        let factory: IDXGIFactory1 = CreateDXGIFactory1().ok()?;
        let mut adapters = 0;
        while let Ok(adapter) = factory.EnumAdapters1(adapters) {
            adapters += 1;
            let mut outputs = 0;
            while let Ok(output) = adapter.EnumOutputs(outputs) {
                outputs += 1;
                let Ok(output) = output.cast::<IDXGIOutput6>() else {
                    continue;
                };
                let Ok(desc) = output.GetDesc1() else {
                    continue;
                };
                if desc.Monitor.0 == monitor {
                    return Some((desc.DeviceName, desc.ColorSpace.0));
                }
            }
        }
        None
    }
}

/// "SDR content brightness" of the display with that GDI name, in 1/1000 of
/// 80 nits.
fn white_level(name: &[u16; 32]) -> Option<u32> {
    use windows::Win32::Devices::Display::*;
    // SAFETY: the arrays are as long as the calls were told; the packets are
    // zeroed and sized as their header says.
    unsafe {
        let (mut paths, mut modes) = (0, 0);
        if GetDisplayConfigBufferSizes(QDC_ONLY_ACTIVE_PATHS, &mut paths, &mut modes).0 != 0 {
            return None;
        }
        let mut path_info = vec![std::mem::zeroed::<DISPLAYCONFIG_PATH_INFO>(); paths as usize];
        let mut mode_info = vec![std::mem::zeroed::<DISPLAYCONFIG_MODE_INFO>(); modes as usize];
        let found = QueryDisplayConfig(
            QDC_ONLY_ACTIVE_PATHS,
            &mut paths,
            path_info.as_mut_ptr(),
            &mut modes,
            mode_info.as_mut_ptr(),
            None,
        );
        if found.0 != 0 {
            return None;
        }
        for path in &path_info[..paths as usize] {
            let mut source = std::mem::zeroed::<DISPLAYCONFIG_SOURCE_DEVICE_NAME>();
            source.header = DISPLAYCONFIG_DEVICE_INFO_HEADER {
                r#type: DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME,
                size: size_of::<DISPLAYCONFIG_SOURCE_DEVICE_NAME>() as u32,
                adapterId: path.sourceInfo.adapterId,
                id: path.sourceInfo.id,
            };
            if DisplayConfigGetDeviceInfo(&mut source.header) != 0
                || source.viewGdiDeviceName != *name
            {
                continue;
            }
            let mut white = std::mem::zeroed::<DISPLAYCONFIG_SDR_WHITE_LEVEL>();
            white.header = DISPLAYCONFIG_DEVICE_INFO_HEADER {
                r#type: DISPLAYCONFIG_DEVICE_INFO_GET_SDR_WHITE_LEVEL,
                size: size_of::<DISPLAYCONFIG_SDR_WHITE_LEVEL>() as u32,
                adapterId: path.targetInfo.adapterId,
                id: path.targetInfo.id,
            };
            if DisplayConfigGetDeviceInfo(&mut white.header) == 0 {
                return Some(white.SDRWhiteLevel);
            }
        }
        None
    }
}

/// What happened to the display since its capture was opened.
pub enum Change {
    Same,
    /// The user moved the SDR brightness slider.
    Scale(f32),
    /// HDR was switched on or off: the capture must be opened again.
    Mode,
}

/// Looks at the display every few seconds, as its colour mode can change while
/// a session runs. On a thread of its own: asking Windows takes long enough to
/// hold up a picture.
pub struct Watch {
    scale: Option<f32>,
    found: Receiver<Option<f32>>,
    /// Ends the thread when dropped.
    _stop: Sender<()>,
}

impl Watch {
    const EVERY: Duration = Duration::from_secs(2);

    pub fn new(monitor: *mut c_void) -> Self {
        let scale = hdr_scale(monitor);
        let (stop, stopped) = mpsc::channel::<()>();
        let (tell, found) = mpsc::channel();
        // Only an identifier, never dereferenced, so it may change threads.
        let monitor = monitor as usize;
        let _ = std::thread::Builder::new()
            .name("remote-hdr".into())
            .spawn(move || {
                while let Err(RecvTimeoutError::Timeout) = stopped.recv_timeout(Self::EVERY) {
                    if tell.send(hdr_scale(monitor as *mut c_void)).is_err() {
                        break;
                    }
                }
            });
        Self {
            scale,
            found,
            _stop: stop,
        }
    }

    pub fn poll(&mut self) -> Change {
        let Some(now) = self.found.try_iter().last() else {
            return Change::Same;
        };
        match (self.scale, now) {
            (None, None) => Change::Same,
            (Some(old), Some(new)) if (old - new).abs() < 1e-4 => Change::Same,
            (Some(_), Some(new)) => {
                self.scale = now;
                Change::Scale(new)
            }
            _ => Change::Mode,
        }
    }
}

fn compile(entry: PCSTR, target: PCSTR) -> Win<Vec<u8>> {
    let (mut code, mut errors) = (None, None);
    // SAFETY: the source outlives the call; the blob is read within its size.
    unsafe {
        D3DCompile(
            hdr::SHADER.as_ptr().cast(),
            hdr::SHADER.len(),
            PCSTR::null(),
            None,
            None::<&ID3DInclude>,
            entry,
            target,
            D3DCOMPILE_OPTIMIZATION_LEVEL3,
            0,
            &mut code,
            Some(&mut errors),
        )?;
        let code = code.ok_or(E_POINTER)?;
        Ok(
            std::slice::from_raw_parts(code.GetBufferPointer().cast::<u8>(), code.GetBufferSize())
                .to_vec(),
        )
    }
}

/// Draws the FP16 desktop into an 8-bit texture as an SDR screen shows it.
pub struct ToneMapper {
    context: ID3D11DeviceContext,
    /// A copy of the desktop, as a texture the shader may read.
    desktop: ID3D11Texture2D,
    view: ID3D11ShaderResourceView,
    target: ID3D11RenderTargetView,
    vertex: ID3D11VertexShader,
    pixel: ID3D11PixelShader,
    params: ID3D11Buffer,
    viewport: D3D11_VIEWPORT,
    scale: f32,
}

impl ToneMapper {
    /// Fails if the shader does not compile, in which case the caller keeps
    /// to the 8-bit capture of an SDR display.
    pub fn new(
        device: &ID3D11Device,
        context: &ID3D11DeviceContext,
        target: &ID3D11Texture2D,
        width: u32,
        height: u32,
        scale: f32,
    ) -> Win<Self> {
        let vertex_code = compile(s!("vs"), s!("vs_5_0"))?;
        let pixel_code = compile(s!("ps"), s!("ps_5_0"))?;
        let desc = D3D11_TEXTURE2D_DESC {
            Width: width,
            Height: height,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_R16G16B16A16_FLOAT,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
            ..Default::default()
        };
        let params_desc = D3D11_BUFFER_DESC {
            ByteWidth: 16,
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32,
            ..Default::default()
        };
        let first = [scale, 0.0, 0.0, 0.0];
        let first = D3D11_SUBRESOURCE_DATA {
            pSysMem: first.as_ptr().cast(),
            ..Default::default()
        };
        // SAFETY: plain COM calls; every pointer outlives its call.
        unsafe {
            let (mut desktop, mut view, mut target_view) = (None, None, None);
            device.CreateTexture2D(&desc, None, Some(&mut desktop))?;
            let desktop = desktop.ok_or(E_POINTER)?;
            device.CreateShaderResourceView(&desktop, None, Some(&mut view))?;
            device.CreateRenderTargetView(target, None, Some(&mut target_view))?;
            let (mut vertex, mut pixel, mut params) = (None, None, None);
            device.CreateVertexShader(&vertex_code, None, Some(&mut vertex))?;
            device.CreatePixelShader(&pixel_code, None, Some(&mut pixel))?;
            device.CreateBuffer(&params_desc, Some(&first), Some(&mut params))?;
            Ok(Self {
                context: context.clone(),
                desktop,
                view: view.ok_or(E_POINTER)?,
                target: target_view.ok_or(E_POINTER)?,
                vertex: vertex.ok_or(E_POINTER)?,
                pixel: pixel.ok_or(E_POINTER)?,
                params: params.ok_or(E_POINTER)?,
                viewport: D3D11_VIEWPORT {
                    Width: width as f32,
                    Height: height as f32,
                    MaxDepth: 1.0,
                    ..Default::default()
                },
                scale,
            })
        }
    }

    pub fn set_scale(&mut self, scale: f32) {
        self.scale = scale;
    }

    /// Draw `frame`, an FP16 texture of the size given to `new`, into the
    /// target.
    pub fn draw(&self, frame: &ID3D11Texture2D) {
        let params = [self.scale, 0.0, 0.0, 0.0];
        // SAFETY: everything belongs to one device. The state is set again
        // each time, as the video processor may have changed it, and the
        // texture is let go of so that nothing reads and writes it at once.
        unsafe {
            let context = &self.context;
            context.CopyResource(&self.desktop, frame);
            context.UpdateSubresource(&self.params, 0, None, params.as_ptr().cast(), 0, 0);
            context.IASetInputLayout(None);
            context.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
            context.VSSetShader(&self.vertex, None);
            context.PSSetShader(&self.pixel, None);
            context.PSSetShaderResources(0, Some(&[Some(self.view.clone())]));
            context.PSSetConstantBuffers(0, Some(&[Some(self.params.clone())]));
            context.RSSetViewports(Some(&[self.viewport]));
            context.OMSetRenderTargets(Some(&[Some(self.target.clone())]), None);
            context.Draw(3, 0);
            context.OMSetRenderTargets(Some(&[None]), None);
            context.PSSetShaderResources(0, Some(&[None]));
        }
    }
}

/// Whether a texture is the FP16 desktop of a display in HDR.
pub fn is_fp16(texture: &ID3D11Texture2D) -> bool {
    let mut desc = D3D11_TEXTURE2D_DESC::default();
    // SAFETY: `desc` outlives the call.
    unsafe { texture.GetDesc(&mut desc) };
    desc.Format == DXGI_FORMAT_R16G16B16A16_FLOAT
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::Foundation::HMODULE;
    use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_WARP;

    /// The bits of a half float; only for normal numbers and zero.
    fn half(x: f32) -> u16 {
        let bits = x.to_bits();
        let sign = (bits >> 16 & 0x8000) as u16;
        if x == 0.0 {
            return sign;
        }
        let exponent = (bits >> 23 & 0xff) as i32 - 127 + 15;
        assert!((1..31).contains(&exponent), "{x}");
        sign | (exponent as u16) << 10 | (bits >> 13 & 0x3ff) as u16
    }

    /// Runs the shader on Windows' software graphics card, so it is compiled
    /// and checked against its reference on machines without HDR too.
    #[test]
    fn the_shader_does_what_its_reference_does() {
        const COLOURS: [[f32; 3]; 8] = [
            [0.0, 0.0, 0.0],
            [1.0, 1.0, 1.0],
            [2.5, 2.5, 2.5],
            [0.5, 0.25, 0.125],
            [0.001953125, 0.03125, 2.0],
            [10.0, 5.0, 0.5],
            [2.0, -0.25, -0.125],
            [-1.0, -0.5, -0.25],
        ];
        let scale = hdr::white_scale(2500);
        let (width, height) = (COLOURS.len() as u32, 2);
        let mut device = None;
        // SAFETY: plain COM calls; every pointer outlives its call, and the
        // mapped picture is read within its pitch and height.
        unsafe {
            D3D11CreateDevice(
                None,
                D3D_DRIVER_TYPE_WARP,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                None,
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                None,
            )
            .unwrap();
            let device: ID3D11Device = device.unwrap();
            let context = device.GetImmediateContext().unwrap();
            let make = |format, usage, bind: i32, access: i32, data: Option<&[u16]>| {
                let desc = D3D11_TEXTURE2D_DESC {
                    Width: width,
                    Height: height,
                    MipLevels: 1,
                    ArraySize: 1,
                    Format: format,
                    SampleDesc: DXGI_SAMPLE_DESC {
                        Count: 1,
                        Quality: 0,
                    },
                    Usage: usage,
                    BindFlags: bind as u32,
                    CPUAccessFlags: access as u32,
                    ..Default::default()
                };
                let first = data.map(|d| D3D11_SUBRESOURCE_DATA {
                    pSysMem: d.as_ptr().cast(),
                    SysMemPitch: width * 8,
                    ..Default::default()
                });
                let mut texture = None;
                device
                    .CreateTexture2D(
                        &desc,
                        first.as_ref().map(std::ptr::from_ref),
                        Some(&mut texture),
                    )
                    .unwrap();
                texture.unwrap()
            };
            let row = COLOURS
                .iter()
                .flat_map(|c| [half(c[0]), half(c[1]), half(c[2]), half(1.0)]);
            let pixels: Vec<u16> = row.clone().chain(row).collect();
            let desktop = make(
                DXGI_FORMAT_R16G16B16A16_FLOAT,
                D3D11_USAGE_DEFAULT,
                D3D11_BIND_SHADER_RESOURCE.0,
                0,
                Some(&pixels),
            );
            let bgra = DXGI_FORMAT_B8G8R8A8_UNORM;
            let target = make(
                bgra,
                D3D11_USAGE_DEFAULT,
                D3D11_BIND_RENDER_TARGET.0,
                0,
                None,
            );
            let copy = make(bgra, D3D11_USAGE_STAGING, 0, D3D11_CPU_ACCESS_READ.0, None);
            assert!(is_fp16(&desktop) && !is_fp16(&target));
            // The scale is changed later, as the brightness slider does.
            let mut tone = ToneMapper::new(&device, &context, &target, width, height, 1.0).unwrap();
            tone.set_scale(scale);
            tone.draw(&desktop);
            context.CopyResource(&copy, &target);
            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            context
                .Map(&copy, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
                .unwrap();
            for y in 0..height as usize {
                for (x, colour) in COLOURS.iter().enumerate() {
                    let at = mapped
                        .pData
                        .cast::<u8>()
                        .add(y * mapped.RowPitch as usize + x * 4);
                    let shown = [*at.add(2), *at.add(1), *at];
                    let wanted = hdr::scrgb_to_sdr(*colour, scale);
                    let close = shown.iter().zip(wanted).all(|(a, b)| a.abs_diff(b) <= 1);
                    assert!(close, "{colour:?}: {shown:?} instead of {wanted:?}");
                }
            }
            context.Unmap(&copy, 0);
        }
    }
}
