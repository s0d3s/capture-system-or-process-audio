#![allow(dead_code)]

#[allow(unsafe_code)]
#[allow(clippy::type_complexity, clippy::not_unsafe_ptr_arg_deref)]
#[cfg(target_os = "macos")]
mod imp {
    use crate::core::traits::CapabilityError;
    use std::ffi::{CStr, CString, c_char, c_double, c_float, c_int, c_uint, c_void};

    #[repr(C)]
    #[derive(Clone, Copy, Debug)]
    pub struct CspaMacProcessObject {
        pub object_id: u32,
        pub pid: u32,
        pub running_output: u32,
        pub bundle_id: [c_char; 256],
    }

    #[repr(C)]
    #[derive(Clone, Copy, Debug)]
    pub struct CspaMacProcessObjectLite {
        pub object_id: u32,
        pub pid: u32,
    }

    #[repr(C)]
    #[derive(Clone, Copy, Debug)]
    pub struct CspaMacOutputDevice {
        pub object_id: u32,
        pub is_default: u32,
        pub nominal_rate_hz: u32,
        pub channels: u32,
        pub uid: [c_char; 256],
        pub name: [c_char; 256],
    }

    #[repr(C)]
    #[derive(Clone, Copy, Debug)]
    pub struct CspaMacInputDevice {
        pub object_id: u32,
        pub is_default: u32,
        pub nominal_rate_hz: u32,
        pub channels: u32,
        pub transport_type: u32,
        pub uid: [c_char; 256],
        pub name: [c_char; 256],
    }

    #[repr(C)]
    #[derive(Clone, Copy, Debug)]
    pub struct CspaMacSckApp {
        pub pid: u32,
        pub bundle_id: [c_char; 256],
        pub app_name: [c_char; 256],
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    pub struct CspaMacRunningApp {
        pub pid: u32,
        pub bundle_id: [c_char; 256],
        pub app_name: [c_char; 256],
        pub exe_path: [c_char; 1024],
    }

    pub type CspaAudioPacketCallback = unsafe extern "C" fn(
        user_data: *mut c_void,
        num_buffers: u32,
        buffer_ptrs: *const *const c_float,
        buffer_channels: *const u32,
        frames: u32,
        timestamp_ns: u64,
        timestamp_valid: u32,
    );

    pub type CspaReleaseUserDataFn = Option<unsafe extern "C" fn(user_data: *mut c_void)>;

    unsafe extern "C" {
        fn cspa_mac_os_version(major_out: *mut u32, minor_out: *mut u32, patch_out: *mut u32);
        fn cspa_mac_sck_preflight() -> c_int;
        fn cspa_mac_sck_request_access() -> c_int;
        fn cspa_mac_microphone_auth_status() -> c_int;
        fn cspa_mac_request_microphone_access(timeout_sec: c_double) -> c_int;
        fn cspa_mac_is_interactive_gui_session() -> c_int;
        fn cspa_mac_bundle_missing_usage_description(plist_key: *const c_char) -> c_int;
        fn cspa_mac_system_audio_tap_preflight() -> c_int;
        fn cspa_mac_request_system_audio_tap() -> c_int;
        fn cspa_mac_open_privacy_settings(kind_code: c_int) -> c_int;
        fn cspa_mac_list_process_pids(
            out_buf: *mut CspaMacProcessObjectLite,
            max_items: u32,
            out_count: *mut u32,
        ) -> c_int;
        fn cspa_mac_list_process_objects(
            out_buf: *mut CspaMacProcessObject,
            max_items: u32,
            out_count: *mut u32,
        ) -> c_int;
        fn cspa_mac_translate_pid_to_process_object(pid: u32, out_object_id: *mut u32) -> c_int;
        fn cspa_mac_copy_default_device_uid(
            is_input: c_int,
            out_uid: *mut c_char,
            uid_cap: u32,
        ) -> c_int;
        fn cspa_mac_has_public_audio_device(is_input: c_int) -> c_int;
        fn cspa_mac_list_output_devices(
            out_buf: *mut CspaMacOutputDevice,
            max_items: u32,
            out_count: *mut u32,
        ) -> c_int;
        fn cspa_mac_list_input_devices(
            out_buf: *mut CspaMacInputDevice,
            max_items: u32,
            out_count: *mut u32,
        ) -> c_int;
        fn cspa_mac_classify_device_uid(
            device_uid: *const c_char,
            out_object_id: *mut u32,
            out_in_channels: *mut u32,
            out_out_channels: *mut u32,
            out_rate_hz: *mut u32,
            out_transport_type: *mut u32,
        ) -> c_int;
        fn cspa_mac_validate_asbd_fields(
            format_id: u32,
            format_flags: u32,
            bits_per_channel: u32,
            sample_rate: c_double,
            channels_per_frame: u32,
            bytes_per_frame: u32,
            out_rate_hz: *mut u32,
            out_channels: *mut u32,
        ) -> c_int;
        fn cspa_mac_cmtime_value_timescale_to_ns(value: i64, timescale: i32, flags: u32) -> u64;
        fn cspa_mac_list_sck_applications(
            out_buf: *mut CspaMacSckApp,
            max_items: u32,
            out_count: *mut u32,
        ) -> c_int;
        fn cspa_mac_list_running_applications(
            out_buf: *mut CspaMacRunningApp,
            max_items: u32,
            out_count: *mut u32,
        ) -> c_int;
        fn cspa_mac_prepare_coreaudio_tap(
            process_objects: *const u32,
            process_count: u32,
            is_process_tap: c_int,
            device_uid: *const c_char,
            mute_tap: c_int,
            callback: CspaAudioPacketCallback,
            user_data: *mut c_void,
            out_rate_hz: *mut u32,
            out_channels: *mut u32,
            out_buffer_frames: *mut u32,
            out_handle: *mut *mut c_void,
        ) -> c_int;
        fn cspa_mac_start_coreaudio_tap(handle: *mut c_void) -> c_int;
        fn cspa_mac_update_coreaudio_tap_processes(
            handle: *mut c_void,
            process_objects: *const u32,
            process_count: u32,
        ) -> c_int;
        fn cspa_mac_close_coreaudio_tap(handle: *mut c_void) -> c_int;
        fn cspa_mac_open_coreaudio_input(
            device_uid: *const c_char,
            auth_override: c_int,
            allow_prompt: c_int,
            callback: CspaAudioPacketCallback,
            user_data: *mut c_void,
            out_rate_hz: *mut u32,
            out_channels: *mut u32,
            out_resolved_uid: *mut c_char,
            resolved_uid_cap: u32,
            out_handle: *mut *mut c_void,
        ) -> c_int;
        fn cspa_mac_close_coreaudio_input(handle: *mut c_void) -> c_int;
        #[cfg(feature = "native-tests")]
        fn cspa_mac_query_device_buffer_frame_size(
            device_uid: *const c_char,
            out_frames: *mut u32,
            out_min_frames: *mut u32,
            out_max_frames: *mut u32,
        ) -> c_int;
        #[cfg(feature = "native-tests")]
        fn cspa_mac_test_sck_delegate_uaf_race(
            callback: CspaAudioPacketCallback,
            user_data: *mut c_void,
            release_user_data: CspaReleaseUserDataFn,
            late_delay_ms: u32,
        ) -> c_int;
        #[cfg(feature = "native-tests")]
        fn cspa_mac_test_sck_shareable_fetch_count() -> u64;
        #[cfg(feature = "native-tests")]
        fn cspa_mac_test_reset_sck_shareable_cache();
        #[cfg(feature = "native-tests")]
        fn cspa_mac_create_test_virtual_mic(
            target_pid: u32,
            mono: c_int,
            uid_cstr: *const c_char,
            out_handle: *mut *mut c_void,
        ) -> c_int;
        #[cfg(feature = "native-tests")]
        fn cspa_mac_destroy_test_virtual_mic(handle: *mut c_void) -> c_int;
        fn cspa_mac_open_sck_app_stream(
            target_pid: u32,
            exclude_current_process: c_int,
            callback: CspaAudioPacketCallback,
            user_data: *mut c_void,
            release_user_data: CspaReleaseUserDataFn,
            out_rate_hz: *mut u32,
            out_channels: *mut u32,
            out_handle: *mut *mut c_void,
        ) -> c_int;
        fn cspa_mac_close_sck_app_stream(handle: *mut c_void) -> c_int;
        fn cspa_mac_register_device_listener(
            callback: unsafe extern "C" fn(user_data: *mut c_void),
            user_data: *mut c_void,
            out_handle: *mut *mut c_void,
        ) -> c_int;
        fn cspa_mac_unregister_device_listener(handle: *mut c_void) -> c_int;
        fn cspa_mac_open_proc_exit_monitor(pid: u32, out_handle: *mut *mut c_void) -> c_int;
        fn cspa_mac_update_proc_exit_monitor_pid(handle: *mut c_void, pid: u32) -> c_int;
        fn cspa_mac_wait_proc_exit_or_wake(handle: *mut c_void) -> c_int;
        fn cspa_mac_wake_proc_exit_monitor(handle: *mut c_void) -> c_int;
        fn cspa_mac_close_proc_exit_monitor(handle: *mut c_void) -> c_int;
    }

    pub fn os_version() -> (u32, u32, u32) {
        let mut major = 15u32;
        let mut minor = 0u32;
        let mut patch = 0u32;
        // SAFETY: passes valid writable pointers.
        unsafe {
            cspa_mac_os_version(&mut major, &mut minor, &mut patch);
        }
        (major, minor, patch)
    }

    pub fn sck_preflight_granted() -> bool {
        // SAFETY: calls `CGPreflightScreenCaptureAccess()` without prompting.
        unsafe { cspa_mac_sck_preflight() != 0 }
    }

    pub fn sck_request_access() -> bool {
        // SAFETY: calls `CGRequestScreenCaptureAccess()` when in an interactive GUI session.
        unsafe { cspa_mac_sck_request_access() != 0 }
    }

    pub fn microphone_auth_status() -> i32 {
        // SAFETY: calls `[AVCaptureDevice authorizationStatusForMediaType:AVMediaTypeAudio]` without prompting.
        unsafe { cspa_mac_microphone_auth_status() }
    }

    pub fn request_microphone_access(timeout_sec: f64) -> i32 {
        // SAFETY: requests `AVMediaTypeAudio` TCC access when `NotDetermined` in an interactive GUI session.
        unsafe { cspa_mac_request_microphone_access(timeout_sec) }
    }

    pub fn is_interactive_gui_session() -> bool {
        // SAFETY: checks `SSH_CONNECTION`/`SSH_TTY` and `CGSessionCopyCurrentDictionary`.
        unsafe { cspa_mac_is_interactive_gui_session() != 0 }
    }

    pub fn bundle_missing_usage_description(plist_key: &str) -> bool {
        let Ok(key_c) = CString::new(plist_key) else {
            return false;
        };
        // SAFETY: passes NUL-terminated `key_c`.
        unsafe { cspa_mac_bundle_missing_usage_description(key_c.as_ptr()) != 0 }
    }

    pub fn system_audio_tap_preflight() -> i32 {
        // SAFETY: side-effect-free preflight inspecting `.app` usage description and `'wat?'`/`'!hog'` status.
        unsafe { cspa_mac_system_audio_tap_preflight() }
    }

    pub fn request_system_audio_tap() -> i32 {
        // SAFETY: creates and immediately destroys a private probe `CATapDescription` in interactive GUI sessions.
        unsafe { cspa_mac_request_system_audio_tap() }
    }

    pub fn open_privacy_settings(kind_code: i32) -> bool {
        // SAFETY: opens `x-apple.systempreferences:` URL via `NSWorkspace` when interactive.
        unsafe { cspa_mac_open_privacy_settings(kind_code) != 0 }
    }

    pub fn classify_device_uid(device_uid: &str) -> Option<(u32, u32, u32, u32, u32)> {
        let uid_c = CString::new(device_uid).ok()?;
        let mut obj_id = 0u32;
        let mut in_ch = 0u32;
        let mut out_ch = 0u32;
        let mut rate_hz = 0u32;
        let mut transport = 0u32;
        // SAFETY: passes valid pointers and NUL-terminated `uid_c`.
        let rc = unsafe {
            cspa_mac_classify_device_uid(
                uid_c.as_ptr(),
                &mut obj_id,
                &mut in_ch,
                &mut out_ch,
                &mut rate_hz,
                &mut transport,
            )
        };
        if rc == 0 && obj_id != 0 {
            Some((obj_id, in_ch, out_ch, rate_hz, transport))
        } else {
            None
        }
    }

    pub fn copy_default_device_uid(is_input: bool) -> Option<String> {
        let mut uid_buf = [0 as c_char; 256];
        // SAFETY: `uid_buf` has 256 writable bytes and is NUL-terminated on success.
        let rc = unsafe {
            cspa_mac_copy_default_device_uid(i32::from(is_input), uid_buf.as_mut_ptr(), 256)
        };
        if rc == 0 {
            // SAFETY: `uid_buf` is NUL-terminated by `cspa_mac_copy_default_device_uid`.
            let uid = unsafe {
                CStr::from_ptr(uid_buf.as_ptr())
                    .to_string_lossy()
                    .into_owned()
            };
            (!uid.is_empty()).then_some(uid)
        } else {
            None
        }
    }

    pub fn has_public_audio_device(is_input: bool) -> Result<(), CapabilityError> {
        // SAFETY: queries default or public Core Audio HAL device presence without side effects.
        if unsafe { cspa_mac_has_public_audio_device(i32::from(is_input)) } != 0 {
            Ok(())
        } else {
            Err(CapabilityError::DeviceUnavailable)
        }
    }

    pub fn validate_asbd_fields(
        format_id: u32,
        format_flags: u32,
        bits_per_channel: u32,
        sample_rate: f64,
        channels_per_frame: u32,
        bytes_per_frame: u32,
    ) -> Result<(u32, u32), CapabilityError> {
        let mut rate_hz = 0u32;
        let mut channels = 0u32;
        // SAFETY: passes valid writable pointers to side-effect-free ASBD validator.
        let rc = unsafe {
            cspa_mac_validate_asbd_fields(
                format_id,
                format_flags,
                bits_per_channel,
                sample_rate,
                channels_per_frame,
                bytes_per_frame,
                &mut rate_hz,
                &mut channels,
            )
        };
        if rc == 0 {
            Ok((rate_hz, channels))
        } else {
            Err(CapabilityError::UnsupportedFormat)
        }
    }

    pub fn cmtime_value_timescale_to_ns(value: i64, timescale: i32, flags: u32) -> u64 {
        // SAFETY: pure integer conversion helper over `CMTime` fields.
        unsafe { cspa_mac_cmtime_value_timescale_to_ns(value, timescale, flags) }
    }

    pub fn list_coreaudio_process_pids() -> Result<Vec<(u32, u32)>, CapabilityError> {
        let mut buf = [CspaMacProcessObjectLite {
            object_id: 0,
            pid: 0,
        }; 512];
        let mut count = 0u32;
        // SAFETY: `buf` has capacity for 512 `CspaMacProcessObjectLite` records.
        let rc = unsafe { cspa_mac_list_process_pids(buf.as_mut_ptr(), 512, &mut count) };
        if rc == -13 {
            crate::permissions::record_system_audio_tap_denied();
            return Err(CapabilityError::PermissionDenied);
        }
        if rc != 0 {
            return Err(CapabilityError::ServerUnavailable);
        }
        Ok(buf
            .iter()
            .take(count as usize)
            .map(|item| (item.object_id, item.pid))
            .collect())
    }

    pub fn list_coreaudio_process_objects()
    -> Result<Vec<(u32, u32, bool, Option<String>)>, CapabilityError> {
        let mut buf = vec![
            CspaMacProcessObject {
                object_id: 0,
                pid: 0,
                running_output: 0,
                bundle_id: [0; 256],
            };
            512
        ];
        let mut count = 0u32;
        // SAFETY: `buf` has capacity for 512 records.
        let rc = unsafe { cspa_mac_list_process_objects(buf.as_mut_ptr(), 512, &mut count) };
        if rc != 0 {
            return Err(CapabilityError::ServerUnavailable);
        }
        let mut out = Vec::with_capacity(count as usize);
        for item in buf.iter().take(count as usize) {
            // SAFETY: `bundle_id` is null-terminated by the bridge.
            let bundle = unsafe {
                CStr::from_ptr(item.bundle_id.as_ptr())
                    .to_string_lossy()
                    .trim()
                    .to_owned()
            };
            let bundle_opt = if bundle.is_empty() {
                None
            } else {
                Some(bundle)
            };
            out.push((
                item.object_id,
                item.pid,
                item.running_output != 0,
                bundle_opt,
            ));
        }
        Ok(out)
    }

    pub fn translate_pid_to_process_object(pid: u32) -> Option<u32> {
        let mut obj = 0u32;
        // SAFETY: queries `kAudioHardwarePropertyTranslatePIDToProcessObject`.
        let rc = unsafe { cspa_mac_translate_pid_to_process_object(pid, &mut obj) };
        if rc == 0 && obj != 0 { Some(obj) } else { None }
    }

    pub fn list_coreaudio_output_devices()
    -> Result<Vec<(u32, String, String, u32, u32, bool)>, CapabilityError> {
        let mut buf = vec![
            CspaMacOutputDevice {
                object_id: 0,
                is_default: 0,
                nominal_rate_hz: 0,
                channels: 0,
                uid: [0; 256],
                name: [0; 256],
            };
            64
        ];
        let mut count = 0u32;
        // SAFETY: `buf` has capacity for 64 records.
        let rc = unsafe { cspa_mac_list_output_devices(buf.as_mut_ptr(), 64, &mut count) };
        if rc != 0 {
            return Err(CapabilityError::ServerUnavailable);
        }
        let mut out = Vec::with_capacity(count as usize);
        for item in buf.iter().take(count as usize) {
            // SAFETY: `uid` and `name` are null-terminated by the bridge.
            let uid = unsafe {
                CStr::from_ptr(item.uid.as_ptr())
                    .to_string_lossy()
                    .into_owned()
            };
            let name = unsafe {
                CStr::from_ptr(item.name.as_ptr())
                    .to_string_lossy()
                    .into_owned()
            };
            out.push((
                item.object_id,
                uid,
                name,
                item.nominal_rate_hz,
                item.channels,
                item.is_default != 0,
            ));
        }
        Ok(out)
    }

    pub fn list_coreaudio_input_devices()
    -> Result<Vec<(u32, String, String, u32, u32, u32, bool)>, CapabilityError> {
        let mut buf = vec![
            CspaMacInputDevice {
                object_id: 0,
                is_default: 0,
                nominal_rate_hz: 0,
                channels: 0,
                transport_type: 0,
                uid: [0; 256],
                name: [0; 256],
            };
            64
        ];
        let mut count = 0u32;
        // SAFETY: `buf` has capacity for 64 records.
        let rc = unsafe { cspa_mac_list_input_devices(buf.as_mut_ptr(), 64, &mut count) };
        if rc != 0 {
            return Err(CapabilityError::ServerUnavailable);
        }
        let mut out = Vec::with_capacity(count as usize);
        for item in buf.iter().take(count as usize) {
            // SAFETY: `uid` and `name` are null-terminated by the bridge.
            let uid = unsafe {
                CStr::from_ptr(item.uid.as_ptr())
                    .to_string_lossy()
                    .into_owned()
            };
            let name = unsafe {
                CStr::from_ptr(item.name.as_ptr())
                    .to_string_lossy()
                    .into_owned()
            };
            out.push((
                item.object_id,
                uid,
                name,
                item.nominal_rate_hz,
                item.channels,
                item.transport_type,
                item.is_default != 0,
            ));
        }
        Ok(out)
    }

    pub fn list_sck_shareable_applications() -> Result<Vec<(u32, String, String)>, CapabilityError>
    {
        if !sck_preflight_granted() {
            return Err(CapabilityError::PermissionDenied);
        }
        let mut buf = vec![
            CspaMacSckApp {
                pid: 0,
                bundle_id: [0; 256],
                app_name: [0; 256],
            };
            256
        ];
        let mut count = 0u32;
        // SAFETY: `buf` has capacity for 256 records.
        let rc = unsafe { cspa_mac_list_sck_applications(buf.as_mut_ptr(), 256, &mut count) };
        if rc != 0 {
            return Err(CapabilityError::ServerUnavailable);
        }
        let mut out = Vec::with_capacity(count as usize);
        for item in buf.iter().take(count as usize) {
            if item.pid == 0 {
                continue;
            }
            // SAFETY: `bundle_id` and `app_name` are null-terminated by the bridge.
            let bundle = unsafe {
                CStr::from_ptr(item.bundle_id.as_ptr())
                    .to_string_lossy()
                    .into_owned()
            };
            let name = unsafe {
                CStr::from_ptr(item.app_name.as_ptr())
                    .to_string_lossy()
                    .into_owned()
            };
            out.push((item.pid, bundle, name));
        }
        Ok(out)
    }

    pub fn list_running_applications() -> Result<Vec<(u32, String, String, String)>, CapabilityError>
    {
        let mut buf = vec![
            CspaMacRunningApp {
                pid: 0,
                bundle_id: [0; 256],
                app_name: [0; 256],
                exe_path: [0; 1024],
            };
            256
        ];
        let mut count = 0u32;
        // SAFETY: `buf` has capacity for 256 records.
        let rc = unsafe { cspa_mac_list_running_applications(buf.as_mut_ptr(), 256, &mut count) };
        if rc != 0 {
            return Err(CapabilityError::ServerUnavailable);
        }
        let mut out = Vec::with_capacity(count as usize);
        for item in buf.iter().take(count as usize) {
            if item.pid == 0 {
                continue;
            }
            // SAFETY: `bundle_id`, `app_name`, and `exe_path` are null-terminated by the bridge.
            let bundle = unsafe {
                CStr::from_ptr(item.bundle_id.as_ptr())
                    .to_string_lossy()
                    .trim()
                    .to_owned()
            };
            let name = unsafe {
                CStr::from_ptr(item.app_name.as_ptr())
                    .to_string_lossy()
                    .trim()
                    .to_owned()
            };
            let exe = unsafe {
                CStr::from_ptr(item.exe_path.as_ptr())
                    .to_string_lossy()
                    .trim()
                    .to_owned()
            };
            out.push((item.pid, bundle, name, exe));
        }
        Ok(out)
    }

    pub struct NativeCoreAudioTapHandle {
        raw: *mut c_void,
        pub rate_hz: u32,
        pub channels: u32,
        pub buffer_frames: u32,
    }

    // SAFETY: `NativeCoreAudioTapHandle` owns a synchronized Objective-C/CoreAudio session handle.
    unsafe impl Send for NativeCoreAudioTapHandle {}
    unsafe impl Sync for NativeCoreAudioTapHandle {}

    impl NativeCoreAudioTapHandle {
        pub fn prepare(
            process_objects: &[u32],
            is_process_tap: bool,
            device_uid: Option<&str>,
            mute_tap: bool,
            callback: CspaAudioPacketCallback,
            user_data: *mut c_void,
        ) -> Result<Self, CapabilityError> {
            let uid_cstr = device_uid.and_then(|s| CString::new(s).ok());
            let uid_ptr = uid_cstr.as_ref().map_or(std::ptr::null(), |c| c.as_ptr());
            let mut rate_hz = 48_000u32;
            let mut channels = 2u32;
            let mut buffer_frames = 0u32;
            let mut raw: *mut c_void = std::ptr::null_mut();
            // SAFETY: `process_objects` and `uid_ptr` are valid during `cspa_mac_prepare_coreaudio_tap`.
            let rc = unsafe {
                cspa_mac_prepare_coreaudio_tap(
                    if process_objects.is_empty() {
                        std::ptr::null()
                    } else {
                        process_objects.as_ptr()
                    },
                    process_objects.len() as u32,
                    i32::from(is_process_tap),
                    uid_ptr,
                    i32::from(mute_tap),
                    callback,
                    user_data,
                    &mut rate_hz,
                    &mut channels,
                    &mut buffer_frames,
                    &mut raw,
                )
            };
            match rc {
                0 if !raw.is_null() => {
                    if !is_process_tap || !process_objects.is_empty() {
                        crate::permissions::record_system_audio_tap_verified_granted();
                    }
                    Ok(Self {
                        raw,
                        rate_hz,
                        channels,
                        buffer_frames,
                    })
                }
                -10 => Err(CapabilityError::InvalidTarget),
                -11 => Err(CapabilityError::DeviceUnavailable),
                -13 => {
                    crate::permissions::record_system_audio_tap_denied();
                    Err(CapabilityError::PermissionDenied)
                }
                -14 => Err(CapabilityError::UnsupportedFormat),
                _ => Err(CapabilityError::ServerUnavailable),
            }
        }

        pub fn start(&mut self) -> Result<(), CapabilityError> {
            if self.raw.is_null() {
                return Err(CapabilityError::ServerUnavailable);
            }
            // SAFETY: `self.raw` is a prepared tap session whose callback context is already wired.
            let rc = unsafe { cspa_mac_start_coreaudio_tap(self.raw) };
            if rc == 0 {
                Ok(())
            } else {
                Err(CapabilityError::ServerUnavailable)
            }
        }

        pub fn update_processes(&self, process_objects: &[u32]) -> Result<(), CapabilityError> {
            if self.raw.is_null() {
                return Err(CapabilityError::ServerUnavailable);
            }
            // SAFETY: `self.raw` is a live tap handle.
            let rc = unsafe {
                cspa_mac_update_coreaudio_tap_processes(
                    self.raw,
                    if process_objects.is_empty() {
                        std::ptr::null()
                    } else {
                        process_objects.as_ptr()
                    },
                    process_objects.len() as u32,
                )
            };
            if rc == 0 {
                // Only record `Granted` when a non-empty `CATapDescription` was actually written
                // to `coreaudiod`; an empty process list returns `0` without touching TCC.
                if !process_objects.is_empty() {
                    crate::permissions::record_system_audio_tap_verified_granted();
                }
                Ok(())
            } else if rc == -13 {
                crate::permissions::record_system_audio_tap_denied();
                Err(CapabilityError::PermissionDenied)
            } else {
                Err(CapabilityError::ServerUnavailable)
            }
        }

        pub fn close(&mut self) {
            if !self.raw.is_null() {
                // SAFETY: stops IOProc and destroys aggregate device and process tap.
                unsafe {
                    let _ = cspa_mac_close_coreaudio_tap(self.raw);
                }
                self.raw = std::ptr::null_mut();
            }
        }
    }

    impl Drop for NativeCoreAudioTapHandle {
        fn drop(&mut self) {
            self.close();
        }
    }

    pub struct NativeCoreAudioInputHandle {
        raw: *mut c_void,
        pub rate_hz: u32,
        pub channels: u32,
        pub resolved_uid: String,
    }

    // SAFETY: `NativeCoreAudioInputHandle` owns a synchronized Core Audio HAL input IOProc handle.
    unsafe impl Send for NativeCoreAudioInputHandle {}
    unsafe impl Sync for NativeCoreAudioInputHandle {}

    impl NativeCoreAudioInputHandle {
        pub fn open(
            device_uid: Option<&str>,
            auth_override: Option<i32>,
            allow_prompt: bool,
            callback: CspaAudioPacketCallback,
            user_data: *mut c_void,
        ) -> Result<Self, CapabilityError> {
            let uid_cstr = match device_uid {
                Some(s) => Some(CString::new(s).map_err(|_| CapabilityError::InvalidTarget)?),
                None => None,
            };
            let uid_ptr = uid_cstr.as_ref().map_or(std::ptr::null(), |c| c.as_ptr());
            let mut rate_hz = 48_000u32;
            let mut channels = 1u32;
            let mut resolved_buf = [0 as c_char; 256];
            let mut raw: *mut c_void = std::ptr::null_mut();
            // SAFETY: passes valid writable pointers and `uid_ptr` for the duration of the call.
            let rc = unsafe {
                cspa_mac_open_coreaudio_input(
                    uid_ptr,
                    auth_override.unwrap_or(-1),
                    i32::from(allow_prompt),
                    callback,
                    user_data,
                    &mut rate_hz,
                    &mut channels,
                    resolved_buf.as_mut_ptr(),
                    256,
                    &mut raw,
                )
            };
            match rc {
                0 if !raw.is_null() => {
                    // SAFETY: `resolved_buf` is NUL-terminated by `cspa_mac_open_coreaudio_input`.
                    let resolved_uid = unsafe {
                        CStr::from_ptr(resolved_buf.as_ptr())
                            .to_string_lossy()
                            .into_owned()
                    };
                    Ok(Self {
                        raw,
                        rate_hz,
                        channels,
                        resolved_uid,
                    })
                }
                -10 => Err(CapabilityError::InvalidTarget),
                -11 => Err(CapabilityError::DeviceUnavailable),
                -12 | -13 => Err(CapabilityError::PermissionDenied),
                -14 => Err(CapabilityError::UnsupportedFormat),
                _ => Err(CapabilityError::ServerUnavailable),
            }
        }

        pub fn close(&mut self) {
            if !self.raw.is_null() {
                // SAFETY: stops and destroys the Core Audio HAL input IOProc.
                unsafe {
                    let _ = cspa_mac_close_coreaudio_input(self.raw);
                }
                self.raw = std::ptr::null_mut();
            }
        }
    }

    impl Drop for NativeCoreAudioInputHandle {
        fn drop(&mut self) {
            self.close();
        }
    }

    #[cfg(feature = "native-tests")]
    pub fn query_device_buffer_frame_size(device_uid: &str) -> Option<(u32, u32, u32)> {
        let uid_c = CString::new(device_uid).ok()?;
        let mut frames = 0u32;
        let mut min_f = 0u32;
        let mut max_f = 0u32;
        // SAFETY: passes NUL-terminated `uid_c` and valid output pointers.
        let rc = unsafe {
            cspa_mac_query_device_buffer_frame_size(
                uid_c.as_ptr(),
                &mut frames,
                &mut min_f,
                &mut max_f,
            )
        };
        (rc == 0 && frames > 0).then_some((frames, min_f, max_f))
    }

    #[cfg(feature = "native-tests")]
    pub fn test_sck_delegate_uaf_race(
        callback: CspaAudioPacketCallback,
        user_data: *mut c_void,
        release_user_data: CspaReleaseUserDataFn,
        late_delay_ms: u32,
    ) -> i32 {
        // SAFETY: exercises `CspaSckOutputDelegate` disarm + serial queue drain + context release.
        unsafe {
            cspa_mac_test_sck_delegate_uaf_race(
                callback,
                user_data,
                release_user_data,
                late_delay_ms,
            )
        }
    }

    #[cfg(feature = "native-tests")]
    pub fn test_sck_shareable_fetch_count() -> u64 {
        // SAFETY: reads mutex-guarded ScreenCaptureKit shareable-content fetch counter.
        unsafe { cspa_mac_test_sck_shareable_fetch_count() }
    }

    #[cfg(feature = "native-tests")]
    pub fn test_reset_sck_shareable_cache() {
        // SAFETY: clears mutex-guarded ScreenCaptureKit shareable-content snapshot cache and counter.
        unsafe { cspa_mac_test_reset_sck_shareable_cache() }
    }

    #[cfg(feature = "native-tests")]
    pub struct NativeTestVirtualMicHandle {
        raw: *mut c_void,
        pub uid: String,
    }

    #[cfg(feature = "native-tests")]
    // SAFETY: `NativeTestVirtualMicHandle` owns a Core Audio aggregate + process tap test fixture.
    unsafe impl Send for NativeTestVirtualMicHandle {}
    #[cfg(feature = "native-tests")]
    unsafe impl Sync for NativeTestVirtualMicHandle {}

    #[cfg(feature = "native-tests")]
    impl NativeTestVirtualMicHandle {
        pub fn create(target_pid: u32, mono: bool, uid: &str) -> Result<Self, CapabilityError> {
            let uid_c = CString::new(uid).map_err(|_| CapabilityError::InvalidTarget)?;
            let mut raw: *mut c_void = std::ptr::null_mut();
            // SAFETY: passes NUL-terminated `uid_c` and valid output pointer.
            let rc = unsafe {
                cspa_mac_create_test_virtual_mic(
                    target_pid,
                    i32::from(mono),
                    uid_c.as_ptr(),
                    &mut raw,
                )
            };
            if rc == 0 && !raw.is_null() {
                Ok(Self {
                    raw,
                    uid: uid.to_owned(),
                })
            } else {
                Err(CapabilityError::ServerUnavailable)
            }
        }

        pub fn destroy(&mut self) {
            if !self.raw.is_null() {
                // SAFETY: destroys the aggregate device and process tap created by `create`.
                unsafe {
                    let _ = cspa_mac_destroy_test_virtual_mic(self.raw);
                }
                self.raw = std::ptr::null_mut();
            }
        }
    }

    #[cfg(feature = "native-tests")]
    impl Drop for NativeTestVirtualMicHandle {
        fn drop(&mut self) {
            self.destroy();
        }
    }

    pub struct NativeSckStreamHandle {
        raw: *mut c_void,
        pub rate_hz: u32,
        pub channels: u32,
    }

    // SAFETY: `NativeSckStreamHandle` owns a synchronized SCStream session handle.
    unsafe impl Send for NativeSckStreamHandle {}
    unsafe impl Sync for NativeSckStreamHandle {}

    impl NativeSckStreamHandle {
        pub fn open(
            target_pid: u32,
            exclude_current_process: bool,
            callback: CspaAudioPacketCallback,
            user_data: *mut c_void,
            release_user_data: CspaReleaseUserDataFn,
        ) -> Result<Self, CapabilityError> {
            if !sck_preflight_granted() {
                if !user_data.is_null()
                    && let Some(rel) = release_user_data
                {
                    // SAFETY: releases caller-transferred `user_data` ownership on early preflight rejection.
                    unsafe { rel(user_data) };
                }
                return Err(CapabilityError::PermissionDenied);
            }
            let mut rate_hz = 48_000u32;
            let mut channels = 2u32;
            let mut raw: *mut c_void = std::ptr::null_mut();
            // SAFETY: starts audio-only SCStream for `target_pid`, transferring `user_data` cleanup to `release_user_data`.
            let rc = unsafe {
                cspa_mac_open_sck_app_stream(
                    target_pid,
                    i32::from(exclude_current_process),
                    callback,
                    user_data,
                    release_user_data,
                    &mut rate_hz,
                    &mut channels,
                    &mut raw,
                )
            };
            match rc {
                0 if !raw.is_null() => Ok(Self {
                    raw,
                    rate_hz,
                    channels,
                }),
                -1 => Err(CapabilityError::PermissionDenied),
                -6 => Err(CapabilityError::TargetNotShareableApplication),
                _ => Err(CapabilityError::ServerUnavailable),
            }
        }

        pub fn close(&mut self) {
            if !self.raw.is_null() {
                // SAFETY: stops SCStream and drains sampleHandlerQueue barrier.
                unsafe {
                    let _ = cspa_mac_close_sck_app_stream(self.raw);
                }
                self.raw = std::ptr::null_mut();
            }
        }
    }

    impl Drop for NativeSckStreamHandle {
        fn drop(&mut self) {
            self.close();
        }
    }

    pub struct NativeDeviceListenerHandle {
        raw: *mut c_void,
    }

    // SAFETY: `NativeDeviceListenerHandle` owns a Core Audio property listener registration.
    unsafe impl Send for NativeDeviceListenerHandle {}
    unsafe impl Sync for NativeDeviceListenerHandle {}

    impl NativeDeviceListenerHandle {
        pub fn register(
            callback: unsafe extern "C" fn(user_data: *mut c_void),
            user_data: *mut c_void,
        ) -> Option<Self> {
            let mut raw: *mut c_void = std::ptr::null_mut();
            // SAFETY: registers `AudioObjectAddPropertyListener` for `kAudioHardwarePropertyDefaultOutputDevice`
            // and `kAudioHardwarePropertyDevices`.
            let rc = unsafe { cspa_mac_register_device_listener(callback, user_data, &mut raw) };
            if rc == 0 && !raw.is_null() {
                Some(Self { raw })
            } else {
                None
            }
        }

        pub fn close(&mut self) {
            if !self.raw.is_null() {
                // SAFETY: unregisters Core Audio property listeners via `AudioObjectRemovePropertyListener`.
                unsafe {
                    let _ = cspa_mac_unregister_device_listener(self.raw);
                }
                self.raw = std::ptr::null_mut();
            }
        }
    }

    impl Drop for NativeDeviceListenerHandle {
        fn drop(&mut self) {
            self.close();
        }
    }

    pub struct NativeProcExitMonitor {
        raw: *mut c_void,
    }

    // SAFETY: `NativeProcExitMonitor` owns a `kqueue` file descriptor synchronized by the kernel.
    unsafe impl Send for NativeProcExitMonitor {}
    unsafe impl Sync for NativeProcExitMonitor {}

    impl NativeProcExitMonitor {
        pub fn open(pid: u32) -> Option<Self> {
            let mut raw: *mut c_void = std::ptr::null_mut();
            // SAFETY: allocates a `kqueue` watching `EVFILT_USER` and optional `EVFILT_PROC`.
            let rc = unsafe { cspa_mac_open_proc_exit_monitor(pid, &mut raw) };
            if rc == 0 && !raw.is_null() {
                Some(Self { raw })
            } else {
                None
            }
        }

        pub fn update_pid(&self, pid: u32) {
            if !self.raw.is_null() {
                // SAFETY: updates the watched `EVFILT_PROC` ident and triggers `EVFILT_USER`.
                unsafe {
                    let _ = cspa_mac_update_proc_exit_monitor_pid(self.raw, pid);
                }
            }
        }

        /// Block in `kevent` until `EVFILT_PROC` `NOTE_EXIT` (`true`) or `EVFILT_USER` wake (`false`).
        pub fn wait_exit_or_wake(&self) -> bool {
            if self.raw.is_null() {
                return false;
            }
            // SAFETY: blocks in `kevent` on `self.raw`.
            unsafe { cspa_mac_wait_proc_exit_or_wake(self.raw) == 1 }
        }

        pub fn wake(&self) {
            if !self.raw.is_null() {
                // SAFETY: triggers `EVFILT_USER` on `self.raw`.
                unsafe {
                    let _ = cspa_mac_wake_proc_exit_monitor(self.raw);
                }
            }
        }

        pub fn close(&mut self) {
            if !self.raw.is_null() {
                // SAFETY: closes the `kqueue` fd and frees the monitor struct.
                unsafe {
                    let _ = cspa_mac_close_proc_exit_monitor(self.raw);
                }
                self.raw = std::ptr::null_mut();
            }
        }
    }

    impl Drop for NativeProcExitMonitor {
        fn drop(&mut self) {
            self.close();
        }
    }

    const _: (c_double, c_uint) = (0.0, 0);
}

#[cfg(target_os = "macos")]
pub use imp::*;
