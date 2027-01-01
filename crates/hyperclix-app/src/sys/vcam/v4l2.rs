//! Linux V4L2 loopback (`v4l2loopback`) YUYV virtual camera output and device discovery.
use super::VcamFormat;
use anyhow::{Context, Result, bail, ensure};
use std::{
    fs::{self, File, OpenOptions},
    io::{self, Write},
    mem::size_of,
    os::unix::{fs::OpenOptionsExt, io::AsRawFd},
    path::{Path, PathBuf},
};

const V4L2_CAP_VIDEO_OUTPUT: u32 = 0x0000_0002;
const V4L2_CAP_DEVICE_CAPS: u32 = 0x8000_0000;
const V4L2_BUF_TYPE_VIDEO_OUTPUT: u32 = 2;
const V4L2_FIELD_NONE: u32 = 1;
const V4L2_PIX_FMT_YUYV: u32 = u32::from_le_bytes(*b"YUYV");
const LOOPBACK_DRIVER: &str = "v4l2 loopback";

const IOC_WRITE: u32 = 1;
const IOC_READ: u32 = 2;

const fn ioc(dir: u32, ty: u8, nr: u8, size: usize) -> libc::Ioctl {
    (((dir) << 30) | ((size as u32) << 16) | ((ty as u32) << 8) | (nr as u32)) as libc::Ioctl
}

const VIDIOC_QUERYCAP: libc::Ioctl = ioc(IOC_READ, b'V', 0, size_of::<V4l2Capability>());
const VIDIOC_S_FMT: libc::Ioctl = ioc(IOC_READ | IOC_WRITE, b'V', 5, size_of::<V4l2Format>());

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct V4l2Capability {
    driver: [u8; 16],
    card: [u8; 32],
    bus_info: [u8; 32],
    version: u32,
    capabilities: u32,
    device_caps: u32,
    reserved: [u32; 3],
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct V4l2PixFormat {
    width: u32,
    height: u32,
    pixelformat: u32,
    field: u32,
    bytesperline: u32,
    sizeimage: u32,
    colorspace: u32,
    priv_: u32,
    flags: u32,
    ycbcr_enc: u32,
    quantization: u32,
    xfer_func: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
union V4l2FormatUnion {
    pix: V4l2PixFormat,
    raw_data: [u8; 200],
    // Matches `struct v4l2_window` pointer alignment in `<linux/videodev2.h>`.
    _align: *mut libc::c_void,
}

#[repr(C)]
struct V4l2Format {
    type_: u32,
    fmt: V4l2FormatUnion,
}

impl V4l2Format {
    fn video_output(pix: V4l2PixFormat) -> Self {
        let mut fmt = V4l2FormatUnion { raw_data: [0; 200] };
        fmt.pix = pix;
        Self {
            type_: V4L2_BUF_TYPE_VIDEO_OUTPUT,
            fmt,
        }
    }
}

/// Discovered `v4l2loopback` device node suitable for virtual camera output.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct V4l2Device {
    pub path: PathBuf,
    pub label: String,
    pub busy: bool,
}

/// Verify that `path` is a writable V4L2 video output device before attaching a camera stream.
pub(crate) fn validate_device(path: &Path) -> Result<()> {
    ensure!(
        !path.as_os_str().is_empty(),
        "V4L2 virtual camera device path cannot be empty"
    );
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)
        .with_context(|| format!("open V4L2 device {}", path.display()))?;
    let cap = query_cap(&file)
        .with_context(|| format!("query V4L2 capabilities on {}", path.display()))?;
    let caps = effective_caps(&cap);
    ensure!(
        (caps & V4L2_CAP_VIDEO_OUTPUT) != 0,
        "{} does not accept V4L2 video output (is it a free v4l2loopback device?)",
        path.display()
    );
    Ok(())
}

/// Scan `/dev/video*` via `VIDIOC_QUERYCAP` and return detected `v4l2loopback` nodes.
pub(crate) fn list_devices() -> Vec<V4l2Device> {
    let Ok(entries) = fs::read_dir("/dev") else {
        return Vec::new();
    };
    let mut candidates: Vec<(u32, PathBuf)> = entries
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name();
            let index = parse_video_index(name.to_str()?)?;
            Some((index, entry.path()))
        })
        .collect();
    candidates.sort_by_key(|(idx, _)| *idx);

    candidates
        .into_iter()
        .filter_map(|(_, path)| probe_device(&path))
        .collect()
}

fn parse_video_index(name: &str) -> Option<u32> {
    let suffix = name.strip_prefix("video")?;
    if suffix.is_empty() || !suffix.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    suffix.parse().ok()
}

fn probe_device(path: &Path) -> Option<V4l2Device> {
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(path)
        .or_else(|_| {
            OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_NONBLOCK)
                .open(path)
        })
        .ok()?;
    let cap = query_cap(&file).ok()?;
    let driver = c_str_bytes(&cap.driver);
    if driver != LOOPBACK_DRIVER || (cap.capabilities & V4L2_CAP_VIDEO_OUTPUT) == 0 {
        return None;
    }
    let effective = effective_caps(&cap);
    let label = c_str_bytes(&cap.card);
    Some(V4l2Device {
        path: path.to_path_buf(),
        label: if label.is_empty() {
            path.display().to_string()
        } else {
            label
        },
        busy: (effective & V4L2_CAP_VIDEO_OUTPUT) == 0,
    })
}

fn effective_caps(cap: &V4l2Capability) -> u32 {
    if (cap.capabilities & V4L2_CAP_DEVICE_CAPS) != 0 {
        cap.device_caps
    } else {
        cap.capabilities
    }
}

fn c_str_bytes(buf: &[u8]) -> String {
    let end = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
    String::from_utf8_lossy(&buf[..end]).trim().to_owned()
}

fn query_cap(file: &File) -> io::Result<V4l2Capability> {
    let mut cap = V4l2Capability::default();
    let rc = unsafe { libc::ioctl(file.as_raw_fd(), VIDIOC_QUERYCAP, &mut cap) };
    if rc < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(cap)
}

pub(super) struct V4l2Camera {
    path: PathBuf,
    file: File,
    width: u32,
    height: u32,
    yuyv_buf: Vec<u8>,
    write_failed: bool,
}

impl V4l2Camera {
    pub(super) fn new(path: &Path, width: u32, height: u32) -> Result<Self> {
        ensure!(
            !path.as_os_str().is_empty(),
            "V4L2 virtual camera device path cannot be empty"
        );
        ensure!(
            width >= 2 && height >= 2 && width.is_multiple_of(2),
            "V4L2 YUYV requires even width >= 2 and height >= 2 (got {width}x{height})"
        );
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(path)
            .with_context(|| format!("open V4L2 device {}", path.display()))?;

        let cap = query_cap(&file)
            .with_context(|| format!("query V4L2 capabilities on {}", path.display()))?;
        let caps = effective_caps(&cap);
        ensure!(
            (caps & V4L2_CAP_VIDEO_OUTPUT) != 0,
            "{} does not accept V4L2 video output (is it a free v4l2loopback device?)",
            path.display()
        );

        let bytesperline = width.checked_mul(2).context("V4L2 stride overflow")?;
        let sizeimage = bytesperline
            .checked_mul(height)
            .context("V4L2 frame size overflow")?;
        let mut fmt = V4l2Format::video_output(V4l2PixFormat {
            width,
            height,
            pixelformat: V4L2_PIX_FMT_YUYV,
            field: V4L2_FIELD_NONE,
            bytesperline,
            sizeimage,
            ..V4l2PixFormat::default()
        });
        let rc = unsafe { libc::ioctl(file.as_raw_fd(), VIDIOC_S_FMT, &mut fmt) };
        if rc < 0 {
            let err = io::Error::last_os_error();
            bail!(
                "configure V4L2 YUYV {width}x{height} on {}: {err}",
                path.display()
            );
        }
        let negotiated = unsafe { fmt.fmt.pix };
        ensure!(
            negotiated.pixelformat == V4L2_PIX_FMT_YUYV
                && negotiated.width == width
                && negotiated.height == height,
            "V4L2 device {} negotiated unexpected format {:08x} ({}x{})",
            path.display(),
            negotiated.pixelformat,
            negotiated.width,
            negotiated.height
        );

        tracing::info!(
            device = %path.display(),
            card = %c_str_bytes(&cap.card),
            "V4L2 virtual camera ready ({width}x{height} YUYV)"
        );
        Ok(Self {
            path: path.to_path_buf(),
            file,
            width,
            height,
            yuyv_buf: vec![0u8; sizeimage as usize],
            write_failed: false,
        })
    }

    pub(super) fn write_yuv(&mut self, format: VcamFormat, packed: &[u8]) {
        if !pack_yuv420_to_yuyv(&mut self.yuyv_buf, packed, format, self.width, self.height) {
            return;
        }
        match self.file.write_all(&self.yuyv_buf) {
            Ok(()) => self.write_failed = false,
            Err(err) if !self.write_failed => {
                self.write_failed = true;
                tracing::warn!(
                    device = %self.path.display(),
                    "V4L2 virtual camera write failed: {err}"
                );
            }
            Err(_) => {}
        }
    }
}

impl Drop for V4l2Camera {
    fn drop(&mut self) {
        tracing::info!(device = %self.path.display(), "V4L2 virtual camera stopped");
    }
}

/// Convert tightly packed `NV12` or `I420` (4:2:0) into packed `YUYV` (4:2:2).
fn pack_yuv420_to_yuyv(
    dst: &mut [u8],
    src: &[u8],
    format: VcamFormat,
    width: u32,
    height: u32,
) -> bool {
    let w = width as usize;
    let h = height as usize;
    if !w.is_multiple_of(2) || w == 0 || h == 0 {
        return false;
    }
    let y_len = w * h;
    let cw = w / 2;
    let ch = h.div_ceil(2);
    let chroma_plane = cw * ch;
    let src_expected = y_len + chroma_plane * 2;
    let dst_expected = w * h * 2;
    if src.len() < src_expected || dst.len() < dst_expected {
        return false;
    }

    let y_plane = &src[..y_len];
    match format {
        VcamFormat::Nv12 => {
            let uv_plane = &src[y_len..src_expected];
            for row in 0..h {
                let y_row = &y_plane[row * w..(row + 1) * w];
                let uv_row = &uv_plane[(row / 2) * w..(row / 2 + 1) * w];
                let out_row = &mut dst[row * w * 2..(row + 1) * w * 2];
                for pair in 0..cw {
                    let i = pair * 2;
                    let o = pair * 4;
                    out_row[o] = y_row[i];
                    out_row[o + 1] = uv_row[i];
                    out_row[o + 2] = y_row[i + 1];
                    out_row[o + 3] = uv_row[i + 1];
                }
            }
        }
        VcamFormat::I420 => {
            let u_plane = &src[y_len..y_len + chroma_plane];
            let v_plane = &src[y_len + chroma_plane..src_expected];
            for row in 0..h {
                let y_row = &y_plane[row * w..(row + 1) * w];
                let u_row = &u_plane[(row / 2) * cw..(row / 2 + 1) * cw];
                let v_row = &v_plane[(row / 2) * cw..(row / 2 + 1) * cw];
                let out_row = &mut dst[row * w * 2..(row + 1) * w * 2];
                for pair in 0..cw {
                    let i = pair * 2;
                    let o = pair * 4;
                    out_row[o] = y_row[i];
                    out_row[o + 1] = u_row[pair];
                    out_row[o + 2] = y_row[i + 1];
                    out_row[o + 3] = v_row[pair];
                }
            }
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn v4l2_abi_matches_linux_headers() {
        assert_eq!(size_of::<V4l2Capability>(), 104);
        assert_eq!(size_of::<V4l2PixFormat>(), 48);
        assert_eq!(VIDIOC_QUERYCAP as u32, 0x8068_5600);
        #[cfg(target_pointer_width = "64")]
        {
            assert_eq!(size_of::<V4l2Format>(), 208);
            assert_eq!(VIDIOC_S_FMT as u32, 0xc0d0_5605);
        }
        assert_eq!(V4L2_PIX_FMT_YUYV, 0x5659_5559);
    }

    #[test]
    fn video_device_name_parser_accepts_only_numeric_nodes() {
        assert_eq!(parse_video_index("video0"), Some(0));
        assert_eq!(parse_video_index("video12"), Some(12));
        assert_eq!(parse_video_index("video"), None);
        assert_eq!(parse_video_index("video0a"), None);
        assert_eq!(parse_video_index("vbi0"), None);
    }

    #[test]
    fn nv12_and_i420_convert_to_identical_yuyv() {
        // 4x2 frame:
        // Row 0 Y: [10, 11, 12, 13]
        // Row 1 Y: [20, 21, 22, 23]
        // Chroma (2x1): pair 0 = (U=100, V=200), pair 1 = (U=110, V=210)
        let nv12 = vec![10, 11, 12, 13, 20, 21, 22, 23, 100, 200, 110, 210];
        let i420 = vec![10, 11, 12, 13, 20, 21, 22, 23, 100, 110, 200, 210];
        let expected = vec![
            10, 100, 11, 200, 12, 110, 13, 210, // row 0
            20, 100, 21, 200, 22, 110, 23, 210, // row 1
        ];

        let mut out_nv12 = vec![0u8; 16];
        assert!(pack_yuv420_to_yuyv(
            &mut out_nv12,
            &nv12,
            VcamFormat::Nv12,
            4,
            2
        ));
        assert_eq!(out_nv12, expected);

        let mut out_i420 = vec![0u8; 16];
        assert!(pack_yuv420_to_yuyv(
            &mut out_i420,
            &i420,
            VcamFormat::I420,
            4,
            2
        ));
        assert_eq!(out_i420, expected);
    }
}
