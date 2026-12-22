use windows::Win32::{
    Devices::Display::{
        DISPLAYCONFIG_MODE_INFO, DISPLAYCONFIG_OUTPUT_TECHNOLOGY_DISPLAYPORT_EMBEDDED,
        DISPLAYCONFIG_OUTPUT_TECHNOLOGY_INTERNAL, DISPLAYCONFIG_OUTPUT_TECHNOLOGY_LVDS,
        DISPLAYCONFIG_OUTPUT_TECHNOLOGY_UDI_EMBEDDED, DISPLAYCONFIG_PATH_INFO, QDC_INCLUDE_HMD,
        QDC_ONLY_ACTIVE_PATHS, QueryDisplayConfig,
    },
    Foundation::ERROR_SUCCESS,
    Graphics::Gdi::{
        DISPLAYCONFIG_PATH_ACTIVE, DISPLAYCONFIG_TARGET_IN_USE, DISPLAYCONFIG_TARGET_IS_HMD,
    },
    UI::WindowsAndMessaging::{GetSystemMetrics, SM_CMONITORS},
};

pub(super) fn single_internal() -> bool {
    // Clones can share one logical monitor. Give CCD room for only one path
    // (source, target and optional desktop image modes); insufficient buffer
    // rejects extra targets just like any other query failure.
    let mut path = DISPLAYCONFIG_PATH_INFO::default();
    let mut paths = 1;
    let mut modes = [DISPLAYCONFIG_MODE_INFO::default(); 3];
    let mut mode_count = modes.len() as u32;
    // SAFETY: Both counts match writable storage for the synchronous call.
    // Active-path queries require a null database topology pointer.
    let result = unsafe {
        QueryDisplayConfig(
            QDC_ONLY_ACTIVE_PATHS | QDC_INCLUDE_HMD,
            &mut paths,
            &mut path,
            &mut mode_count,
            modes.as_mut_ptr(),
            None,
        )
    };
    result == ERROR_SUCCESS
        && paths == 1
        && active_panel(&path)
        && unsafe { GetSystemMetrics(SM_CMONITORS) == 1 }
}

fn active_panel(path: &DISPLAYCONFIG_PATH_INFO) -> bool {
    let target = &path.targetInfo;
    path.flags & DISPLAYCONFIG_PATH_ACTIVE != 0
        && target.targetAvailable.as_bool()
        && target.statusFlags & DISPLAYCONFIG_TARGET_IN_USE != 0
        && target.statusFlags & DISPLAYCONFIG_TARGET_IS_HMD == 0
        && matches!(
            target.outputTechnology,
            DISPLAYCONFIG_OUTPUT_TECHNOLOGY_DISPLAYPORT_EMBEDDED
                | DISPLAYCONFIG_OUTPUT_TECHNOLOGY_UDI_EMBEDDED
                | DISPLAYCONFIG_OUTPUT_TECHNOLOGY_LVDS
                | DISPLAYCONFIG_OUTPUT_TECHNOLOGY_INTERNAL
        )
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::Devices::Display::{
        DISPLAYCONFIG_OUTPUT_TECHNOLOGY_DISPLAYPORT_EXTERNAL,
        DISPLAYCONFIG_OUTPUT_TECHNOLOGY_OTHER, DISPLAYCONFIG_OUTPUT_TECHNOLOGY_UDI_EXTERNAL,
        DISPLAYCONFIG_PATH_TARGET_INFO,
    };

    #[test]
    fn distinguish_embedded_connectors_from_external_and_unavailable_targets() {
        let mut path = DISPLAYCONFIG_PATH_INFO {
            flags: DISPLAYCONFIG_PATH_ACTIVE,
            targetInfo: DISPLAYCONFIG_PATH_TARGET_INFO {
                targetAvailable: true.into(),
                statusFlags: DISPLAYCONFIG_TARGET_IN_USE,
                ..Default::default()
            },
            ..Default::default()
        };
        for (technology, accepted) in [
            (DISPLAYCONFIG_OUTPUT_TECHNOLOGY_DISPLAYPORT_EXTERNAL, false),
            (DISPLAYCONFIG_OUTPUT_TECHNOLOGY_DISPLAYPORT_EMBEDDED, true),
            (DISPLAYCONFIG_OUTPUT_TECHNOLOGY_UDI_EXTERNAL, false),
            (DISPLAYCONFIG_OUTPUT_TECHNOLOGY_UDI_EMBEDDED, true),
            (DISPLAYCONFIG_OUTPUT_TECHNOLOGY_OTHER, false),
            (DISPLAYCONFIG_OUTPUT_TECHNOLOGY_LVDS, true),
            (DISPLAYCONFIG_OUTPUT_TECHNOLOGY_INTERNAL, true),
        ] {
            path.targetInfo.outputTechnology = technology;
            assert_eq!(active_panel(&path), accepted, "{technology:?}");
        }
        path.targetInfo.outputTechnology = DISPLAYCONFIG_OUTPUT_TECHNOLOGY_INTERNAL;
        path.targetInfo.statusFlags |= DISPLAYCONFIG_TARGET_IS_HMD;
        assert!(!active_panel(&path));
        path.targetInfo.statusFlags = DISPLAYCONFIG_TARGET_IN_USE;
        path.targetInfo.targetAvailable = false.into();
        assert!(!active_panel(&path));
    }
}
