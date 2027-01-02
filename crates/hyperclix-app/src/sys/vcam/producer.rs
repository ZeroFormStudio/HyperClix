//! Producer access to the camera's shared NV12 frame.
use super::{
    OwnedHandle, VcamFormat,
    frame::{FrameMap, FrameSpec, OWNER_SID, SLOT_ID, SLOT_SIZE},
};
use windows::{
    Win32::{
        Foundation::{HANDLE, HLOCAL, LocalFree},
        Media::MediaFoundation::IMFAttributes,
        Security::{
            Authorization::ConvertSidToStringSidW, GetTokenInformation, SECURITY_MAX_SID_SIZE,
            TOKEN_QUERY, TOKEN_USER, TokenUser,
        },
        System::{
            Memory::{FILE_MAP_WRITE, OpenFileMappingW},
            Threading::{
                GetCurrentProcess, MUTEX_MODIFY_STATE, OpenMutexW, OpenProcessToken,
                SYNCHRONIZATION_SYNCHRONIZE,
            },
        },
    },
    core::{HSTRING, PWSTR, Result},
};

fn owner_sid() -> Result<HSTRING> {
    let mut token = HANDLE::default();
    unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token)? };
    let token = OwnedHandle::new(token);
    const SIZE: usize = size_of::<TOKEN_USER>() + SECURITY_MAX_SID_SIZE as usize;
    let mut data = [0usize; SIZE.div_ceil(size_of::<usize>())];
    let mut written = 0;
    let mut sid = PWSTR::null();
    unsafe {
        GetTokenInformation(
            token.raw(),
            TokenUser,
            Some(data.as_mut_ptr().cast()),
            SIZE as u32,
            &mut written,
        )?;
        let user = &*data.as_ptr().cast::<TOKEN_USER>();
        ConvertSidToStringSidW(user.User.Sid, &mut sid)?;
        let result = HSTRING::from_wide(sid.as_wide());
        let _ = LocalFree(Some(HLOCAL(sid.0.cast())));
        Ok(result)
    }
}

pub(super) fn configure(spec: FrameSpec, attrs: &IMFAttributes) -> Result<()> {
    unsafe {
        attrs.SetGUID(&SLOT_ID, &spec.id)?;
        attrs.SetUINT64(&SLOT_SIZE, spec.size())?;
        attrs.SetString(&OWNER_SID, &owner_sid()?)
    }
}

pub(super) fn open(spec: FrameSpec, scope: &str) -> Result<FrameMap> {
    let (name, lock) = spec.names(scope);
    let mapping = OwnedHandle::new(unsafe { OpenFileMappingW(FILE_MAP_WRITE.0, false, &name)? });
    let mutex = OwnedHandle::new(unsafe {
        OpenMutexW(
            SYNCHRONIZATION_SYNCHRONIZE | MUTEX_MODIFY_STATE,
            false,
            &lock,
        )?
    });
    FrameMap::map(mapping, mutex, spec.section_bytes())
}

/// Read the streaming flag from the shared section. Returns `None` on mutex timeout.
pub(super) fn poll_active(slot: &mut FrameMap, spec: FrameSpec) -> Option<bool> {
    let offset = spec.bytes();
    slot.access(20, |buf| {
        u32::from_le_bytes(buf[offset..offset + 4].try_into().unwrap_or([0; 4])) != 0
    })
}

pub(super) fn clear(slot: &mut FrameMap, spec: FrameSpec) {
    let pixels = spec.bytes();
    slot.access(10, |dst| {
        let (y, uv) = dst[..pixels].split_at_mut(pixels * 2 / 3);
        y.fill(16);
        uv.fill(128);
    });
}

/// Write a frame only while the source's streaming flag is active.
/// Returns `false` only when the flag was explicitly observed as inactive (`0`).
pub(super) fn write_if_active(
    slot: &mut FrameMap,
    spec: FrameSpec,
    format: VcamFormat,
    packed: &[u8],
) -> bool {
    let pixels = spec.bytes();
    if packed.len() != pixels {
        return true;
    }
    slot.access(0, |dst| {
        let active = u32::from_le_bytes(dst[pixels..pixels + 4].try_into().unwrap_or([0; 4])) != 0;
        if !active {
            return false;
        }
        let dst = &mut dst[..pixels];
        match format {
            VcamFormat::Nv12 => dst.copy_from_slice(packed),
            VcamFormat::I420 => {
                let y_len = packed.len() / 3 * 2;
                let (y, chroma) = packed.split_at(y_len);
                let (u, v) = chroma.split_at(y_len / 4);
                dst[..y_len].copy_from_slice(y);
                for (pair, (&u, &v)) in dst[y_len..]
                    .as_chunks_mut::<2>()
                    .0
                    .iter_mut()
                    .zip(u.iter().zip(v))
                {
                    *pair = [u, v];
                }
            }
        }
        true
    })
    .unwrap_or(true)
}
