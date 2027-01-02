//! Camera source access to the latest decoded frame.
use super::{
    OwnedHandle,
    frame::{FrameMap, FrameSpec, OWNER_SID, SLOT_ID, SLOT_SIZE},
};
use windows::{
    Win32::{
        Foundation::{E_INVALIDARG, HLOCAL, INVALID_HANDLE_VALUE, LocalFree},
        Media::MediaFoundation::IMFAttributes,
        Security::{
            Authorization::{
                ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
            },
            PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES,
        },
        System::{
            Memory::{CreateFileMappingW, PAGE_READWRITE},
            Threading::CreateMutexW,
        },
    },
    core::{HSTRING, Result},
};

pub(super) fn spec(attrs: &IMFAttributes) -> Result<FrameSpec> {
    let size = unsafe { attrs.GetUINT64(&SLOT_SIZE)? };
    FrameSpec::checked(
        unsafe { attrs.GetGUID(&SLOT_ID)? },
        (size >> 32) as u32,
        size as u32,
    )
}

pub(super) fn create_slot(attrs: &IMFAttributes, spec: FrameSpec) -> Result<FrameMap> {
    let mut sid = [0u16; 192];
    let mut n = 0;
    unsafe { attrs.GetString(&OWNER_SID, &mut sid, Some(&mut n))? };
    let sid = String::from_utf16_lossy(&sid[..n as usize]);
    if !sid.starts_with("S-1-") || !sid[4..].bytes().all(|c| c.is_ascii_digit() || c == b'-') {
        return Err(E_INVALIDARG.into());
    }
    let sddl = HSTRING::from(format!("D:P(A;;GA;;;SY)(A;;GA;;;LS)(A;;GA;;;{sid})"));
    let mut descriptor = PSECURITY_DESCRIPTOR::default();
    unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            &sddl,
            SDDL_REVISION_1,
            &mut descriptor,
            None,
        )?
    };
    let security = SECURITY_ATTRIBUTES {
        nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: descriptor.0,
        bInheritHandle: false.into(),
    };
    let (name, lock) = spec.names(if cfg!(test) { "Local" } else { "Global" });
    let mutex = unsafe { CreateMutexW(Some(&security), false, &lock) };
    let mapping = unsafe {
        CreateFileMappingW(
            INVALID_HANDLE_VALUE,
            Some(&security),
            PAGE_READWRITE,
            0,
            spec.section_bytes() as u32,
            &name,
        )
    };
    unsafe {
        let _ = LocalFree(Some(HLOCAL(descriptor.0)));
    }
    let mapping = mapping.map(OwnedHandle::new);
    let mutex = OwnedHandle::new(mutex?);
    let mut slot = FrameMap::map(mapping?, mutex, spec.section_bytes())?;
    slot.access(20, |frame| {
        let pixels = spec.bytes();
        let (y, uv) = frame[..pixels].split_at_mut(pixels * 2 / 3);
        y.fill(16);
        uv.fill(128);
        frame[pixels..pixels + 4].copy_from_slice(&1u32.to_le_bytes());
    });
    Ok(slot)
}

pub(super) fn mark_inactive(slot: &mut FrameMap, spec: FrameSpec) {
    let offset = spec.bytes();
    slot.access(20, |frame| {
        frame[offset..offset + 4].copy_from_slice(&0u32.to_le_bytes());
    });
}
