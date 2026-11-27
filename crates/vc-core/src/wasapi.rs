//! Прямой движок Windows Core Audio (WASAPI Shared Mode) и управление устройствами по умолчанию
//! (`IMMDeviceEnumerator` + `IPolicyConfig`) через чистый COM ABI без зависимости от версии `windows-rs`.


/// Расшифровывает типовые коды ошибок Windows WASAPI в понятное русское описание.
pub fn explain_wasapi_hr(hr: i32) -> &'static str {
    match hr as u32 {
        0x8889_0004 => "Аудиоустройство было отключено или перезагружено Windows",
        0x8889_0008 => "Устройство не поддерживает формат 48 кГц",
        0x8889_000A => "Устройство занято другой программой в монопольном режиме",
        0x8889_000F => "Не удалось инициализировать аудиопоток устройства",
        0x8889_0010 => "Служба Windows Audio (Audiosrv) остановлена или перезапускается",
        0x8889_0017 => "Аудиопоток превысил допустимую загрузку процессора (CPU) — закройте тяжёлые программы",
        0x8007_0005 => "Нет доступа к микрофону (проверьте «Параметры Windows -> Конфиденциальность -> Микрофон»)",
        0x8007_0490 => "Выбранное аудиоустройство не найдено в системе",
        _ => "Системная ошибка Windows Audio",
    }
}

#[derive(Debug, Clone)]
pub struct AudioEndpointInfo {
    pub id: String,
    pub name: String,
    pub is_default: bool,
    pub is_virtual_cable: bool,
}

#[cfg(windows)]
mod win_impl {
    use super::AudioEndpointInfo;
    use std::ffi::c_void;
    use std::ptr;

    const COINIT_MULTITHREADED: u32 = 0x0;
    const CLSCTX_ALL: u32 = 0x17;
    const DEVICE_STATE_ACTIVE: u32 = 0x0000_0001;
    const STGM_READ: u32 = 0x0000_0000;
    const VT_LPWSTR: u16 = 31;

    const E_RENDER: u32 = 0;
    const E_CAPTURE: u32 = 1;
    const E_CONSOLE: u32 = 0;
    const E_MULTIMEDIA: u32 = 1;
    const E_COMMUNICATIONS: u32 = 2;

    const AUDCLNT_SHAREMODE_SHARED: u32 = 0;
    const AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM: u32 = 0x8000_0000;
    const AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY: u32 = 0x0800_0000;
    const AUDCLNT_BUFFERFLAGS_SILENT: u32 = 0x0000_0002;

    const WAVE_FORMAT_PCM: u16 = 1;
    const WAVE_FORMAT_IEEE_FLOAT: u16 = 3;

    const TARGET_SR: u32 = 48_000;

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct Guid {
        data1: u32,
        data2: u16,
        data3: u16,
        data4: [u8; 8],
    }

    const CLSID_MM_DEVICE_ENUMERATOR: Guid = Guid {
        data1: 0xBCDE0395,
        data2: 0xE52F,
        data3: 0x467C,
        data4: [0x8E, 0x3D, 0xC4, 0x57, 0x92, 0x91, 0x69, 0x2E],
    };
    const IID_IMM_DEVICE_ENUMERATOR: Guid = Guid {
        data1: 0xA95664D2,
        data2: 0x9614,
        data3: 0x4F35,
        data4: [0xA7, 0x46, 0xDE, 0x8D, 0xB6, 0x36, 0x17, 0xE6],
    };
    const CLSID_POLICY_CONFIG_CLIENT: Guid = Guid {
        data1: 0x870AF99C,
        data2: 0x171D,
        data3: 0x4F9E,
        data4: [0xAF, 0x0D, 0xE6, 0x3D, 0xF4, 0x0C, 0x2B, 0xC9],
    };
    const IID_IPOLICY_CONFIG: Guid = Guid {
        data1: 0xF8679F50,
        data2: 0x850A,
        data3: 0x41CF,
        data4: [0x9C, 0x72, 0x43, 0x0F, 0x29, 0x02, 0x90, 0xC8],
    };
    const IID_IPOLICY_CONFIG_VISTA: Guid = Guid {
        data1: 0x568B9108,
        data2: 0x44BF,
        data3: 0x40B4,
        data4: [0x90, 0x06, 0x86, 0xAF, 0xE5, 0xB5, 0xA6, 0x20],
    };
    const IID_IAUDIO_CLIENT: Guid = Guid {
        data1: 0x1CB9AD4C,
        data2: 0xDBFA,
        data3: 0x4C32,
        data4: [0xB1, 0x78, 0xC2, 0xF5, 0x68, 0xA7, 0x03, 0xB2],
    };
    const IID_IAUDIO_CAPTURE_CLIENT: Guid = Guid {
        data1: 0xC8ADBD64,
        data2: 0xE71E,
        data3: 0x48A0,
        data4: [0xA4, 0xDE, 0x18, 0x5C, 0x39, 0x5C, 0xD3, 0x17],
    };
    const IID_IAUDIO_RENDER_CLIENT: Guid = Guid {
        data1: 0xF294ACFC,
        data2: 0x3146,
        data3: 0x4483,
        data4: [0xA7, 0xBF, 0xAD, 0xDC, 0xA7, 0xC2, 0x60, 0xE2],
    };
    const PKEY_DEVICE_FRIENDLY_NAME: PropertyKey = PropertyKey {
        fmtid: Guid {
            data1: 0xA45C254E,
            data2: 0xDF1C,
            data3: 0x4EFD,
            data4: [0x80, 0x20, 0x67, 0xD1, 0x46, 0xA8, 0x50, 0xE0],
        },
        pid: 14,
    };

    #[repr(C)]
    struct PropertyKey {
        fmtid: Guid,
        pid: u32,
    }

    #[repr(C)]
    struct PropVariant {
        vt: u16,
        reserved1: u16,
        reserved2: u16,
        reserved3: u16,
        data: [usize; 2],
    }

    impl Default for PropVariant {
        fn default() -> Self {
            Self {
                vt: 0,
                reserved1: 0,
                reserved2: 0,
                reserved3: 0,
                data: [0, 0],
            }
        }
    }

    #[repr(C, packed)]
    #[derive(Clone, Copy)]
    struct WaveFormatEx {
        w_format_tag: u16,
        n_channels: u16,
        n_samples_per_sec: u32,
        n_avg_bytes_per_sec: u32,
        n_block_align: u16,
        w_bits_per_sample: u16,
        cb_size: u16,
    }

    #[link(name = "ole32")]
    extern "system" {
        fn CoInitializeEx(pv_reserved: *mut c_void, dw_co_init: u32) -> i32;
        fn CoUninitialize();
        fn CoCreateInstance(
            rclsid: *const Guid,
            p_unk_outer: *mut c_void,
            dw_cls_context: u32,
            riid: *const Guid,
            ppv: *mut *mut c_void,
        ) -> i32;
        fn CoTaskMemFree(pv: *mut c_void);
        fn PropVariantClear(pvar: *mut PropVariant) -> i32;
    }

    struct ComGuard {
        should_uninit: bool,
    }

    impl ComGuard {
        fn init() -> Self {
            let hr = unsafe { CoInitializeEx(ptr::null_mut(), COINIT_MULTITHREADED) };
            // S_OK (0) или S_FALSE (1) требуют парного CoUninitialize;
            // RPC_E_CHANGED_MODE (0x80010106) означает, что поток уже инициализирован как STA — трогать нельзя.
            Self {
                should_uninit: hr == 0 || hr == 1,
            }
        }
    }

    impl Drop for ComGuard {
        fn drop(&mut self) {
            if self.should_uninit {
                unsafe { CoUninitialize() };
            }
        }
    }

    // --- Базовые COM vtables ---
    #[repr(C)]
    struct IUnknownVtbl {
        _query_interface: usize,
        _add_ref: usize,
        release: unsafe extern "system" fn(*mut c_void) -> u32,
    }

    unsafe fn com_release(ptr: *mut c_void) {
        if !ptr.is_null() {
            let vtbl = *(ptr as *const *const IUnknownVtbl);
            ((*vtbl).release)(ptr);
        }
    }

    #[repr(C)]
    struct IMMDeviceEnumeratorVtbl {
        _base: IUnknownVtbl,
        enum_audio_endpoints: unsafe extern "system" fn(
            *mut c_void,
            u32,
            u32,
            *mut *mut c_void,
        ) -> i32,
        get_default_audio_endpoint: unsafe extern "system" fn(
            *mut c_void,
            u32,
            u32,
            *mut *mut c_void,
        ) -> i32,
        get_device: unsafe extern "system" fn(
            *mut c_void,
            *const u16,
            *mut *mut c_void,
        ) -> i32,
    }

    #[repr(C)]
    struct IMMDeviceCollectionVtbl {
        _base: IUnknownVtbl,
        get_count: unsafe extern "system" fn(*mut c_void, *mut u32) -> i32,
        item: unsafe extern "system" fn(*mut c_void, u32, *mut *mut c_void) -> i32,
    }

    #[repr(C)]
    struct IMMDeviceVtbl {
        _base: IUnknownVtbl,
        activate: unsafe extern "system" fn(
            *mut c_void,
            *const Guid,
            u32,
            *mut c_void,
            *mut *mut c_void,
        ) -> i32,
        open_property_store: unsafe extern "system" fn(
            *mut c_void,
            u32,
            *mut *mut c_void,
        ) -> i32,
        get_id: unsafe extern "system" fn(*mut c_void, *mut *mut u16) -> i32,
    }

    #[repr(C)]
    struct IPropertyStoreVtbl {
        _base: IUnknownVtbl,
        _get_count: usize,
        _get_at: usize,
        get_value: unsafe extern "system" fn(
            *mut c_void,
            *const PropertyKey,
            *mut PropVariant,
        ) -> i32,
    }

    #[repr(C)]
    struct IPolicyConfigVtbl {
        _base: IUnknownVtbl,     // 0..2
        _get_mix_format: usize,  // 3
        _get_dev_format: usize,  // 4
        _reset_dev_format: usize,// 5
        _set_dev_format: usize,  // 6
        _get_proc_period: usize, // 7
        _set_proc_period: usize, // 8
        _get_share_mode: usize,  // 9
        _set_share_mode: usize,  // 10
        _get_prop_val: usize,    // 11
        _set_prop_val: usize,    // 12
        set_default_endpoint: unsafe extern "system" fn(*mut c_void, *const u16, u32) -> i32, // 13
    }

    #[repr(C)]
    struct IPolicyConfigVistaVtbl {
        _base: IUnknownVtbl,     // 0..2
        _get_mix_format: usize,  // 3
        _get_dev_format: usize,  // 4
        _set_dev_format: usize,  // 5
        _get_proc_period: usize, // 6
        _set_proc_period: usize, // 7
        _get_share_mode: usize,  // 8
        _set_share_mode: usize,  // 9
        _get_prop_val: usize,    // 10
        _set_prop_val: usize,    // 11
        set_default_endpoint: unsafe extern "system" fn(*mut c_void, *const u16, u32) -> i32, // 12
    }

    #[repr(C)]
    struct IAudioClientVtbl {
        _base: IUnknownVtbl, // 0..2
        initialize: unsafe extern "system" fn(
            *mut c_void,
            u32,
            u32,
            i64,
            i64,
            *const WaveFormatEx,
            *const Guid,
        ) -> i32, // 3
        get_buffer_size: unsafe extern "system" fn(*mut c_void, *mut u32) -> i32,      // 4
        _get_stream_latency: usize,                                                    // 5
        get_current_padding: unsafe extern "system" fn(*mut c_void, *mut u32) -> i32,  // 6
        _is_format_supported: usize,                                                   // 7
        _get_mix_format: usize,                                                        // 8
        _get_device_period: usize,                                                     // 9
        start: unsafe extern "system" fn(*mut c_void) -> i32,                          // 10
        stop: unsafe extern "system" fn(*mut c_void) -> i32,                           // 11
        reset: unsafe extern "system" fn(*mut c_void) -> i32,                          // 12
        _set_event_handle: usize,                                                      // 13
        get_service: unsafe extern "system" fn(*mut c_void, *const Guid, *mut *mut c_void) -> i32, // 14
    }

    #[repr(C)]
    struct IAudioCaptureClientVtbl {
        _base: IUnknownVtbl,
        get_buffer: unsafe extern "system" fn(
            *mut c_void,
            *mut *mut u8,
            *mut u32,
            *mut u32,
            *mut u64,
            *mut u64,
        ) -> i32,
        release_buffer: unsafe extern "system" fn(*mut c_void, u32) -> i32,
        get_next_packet_size: unsafe extern "system" fn(*mut c_void, *mut u32) -> i32,
    }

    #[repr(C)]
    struct IAudioRenderClientVtbl {
        _base: IUnknownVtbl,
        get_buffer: unsafe extern "system" fn(*mut c_void, u32, *mut *mut u8) -> i32,
        release_buffer: unsafe extern "system" fn(*mut c_void, u32, u32) -> i32,
    }

    unsafe fn utf16_ptr_to_string(p: *const u16) -> String {
        if p.is_null() {
            return String::new();
        }
        let mut len = 0usize;
        while *p.add(len) != 0 {
            len += 1;
            if len > 4096 {
                break;
            }
        }
        String::from_utf16_lossy(std::slice::from_raw_parts(p, len))
    }

    fn to_wide_null(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    fn is_virtual_cable_name(name: &str) -> bool {
        let low = name.to_ascii_lowercase();
        low.contains("vb-audio") || low.contains("cable input") || low.contains("cable output")
    }

    unsafe fn create_enumerator() -> Result<*mut c_void, String> {
        let mut enumerator: *mut c_void = ptr::null_mut();
        let hr = CoCreateInstance(
            &CLSID_MM_DEVICE_ENUMERATOR,
            ptr::null_mut(),
            CLSCTX_ALL,
            &IID_IMM_DEVICE_ENUMERATOR,
            &mut enumerator,
        );
        if hr < 0 || enumerator.is_null() {
            return Err(format!("CoCreateInstance(MMDeviceEnumerator) failed: 0x{:08X}", hr as u32));
        }
        Ok(enumerator)
    }

    unsafe fn device_id_and_name(dev: *mut c_void) -> (String, String) {
        let vtbl = *(dev as *const *const IMMDeviceVtbl);
        let mut id_ptr: *mut u16 = ptr::null_mut();
        let id = if ((*vtbl).get_id)(dev, &mut id_ptr) >= 0 && !id_ptr.is_null() {
            let s = utf16_ptr_to_string(id_ptr);
            CoTaskMemFree(id_ptr as *mut c_void);
            s
        } else {
            String::new()
        };

        let mut store: *mut c_void = ptr::null_mut();
        let mut name = String::new();
        if ((*vtbl).open_property_store)(dev, STGM_READ, &mut store) >= 0 && !store.is_null() {
            let svtbl = *(store as *const *const IPropertyStoreVtbl);
            let mut pv = PropVariant::default();
            if ((*svtbl).get_value)(store, &PKEY_DEVICE_FRIENDLY_NAME, &mut pv) >= 0 {
                if pv.vt == VT_LPWSTR && pv.data[0] != 0 {
                    name = utf16_ptr_to_string(pv.data[0] as *const u16);
                }
                PropVariantClear(&mut pv);
            }
            com_release(store);
        }
        (id, name)
    }

    unsafe fn get_default_id_for_flow_role(
        enumerator: *mut c_void,
        flow: u32,
        role: u32,
    ) -> Option<String> {
        let evtbl = *(enumerator as *const *const IMMDeviceEnumeratorVtbl);
        let mut def_dev: *mut c_void = ptr::null_mut();
        let hr = ((*evtbl).get_default_audio_endpoint)(enumerator, flow, role, &mut def_dev);
        if hr < 0 || def_dev.is_null() {
            return None;
        }
        let (id, _) = device_id_and_name(def_dev);
        com_release(def_dev);
        if id.is_empty() { None } else { Some(id) }
    }

    unsafe fn get_default_id_for_flow(enumerator: *mut c_void, flow: u32) -> Option<String> {
        get_default_id_for_flow_role(enumerator, flow, E_CONSOLE)
    }

    fn list_endpoints_for_flow(flow: u32) -> Vec<AudioEndpointInfo> {
        let _com = ComGuard::init();
        unsafe {
            let Ok(enumerator) = create_enumerator() else {
                return Vec::new();
            };
            let default_id = get_default_id_for_flow(enumerator, flow);
            let evtbl = *(enumerator as *const *const IMMDeviceEnumeratorVtbl);
            let mut coll: *mut c_void = ptr::null_mut();
            let mut out = Vec::new();

            if ((*evtbl).enum_audio_endpoints)(enumerator, flow, DEVICE_STATE_ACTIVE, &mut coll) >= 0
                && !coll.is_null()
            {
                let cvtbl = *(coll as *const *const IMMDeviceCollectionVtbl);
                let mut count: u32 = 0;
                if ((*cvtbl).get_count)(coll, &mut count) >= 0 {
                    for i in 0..count {
                        let mut dev: *mut c_void = ptr::null_mut();
                        if ((*cvtbl).item)(coll, i, &mut dev) >= 0 && !dev.is_null() {
                            let (id, name) = device_id_and_name(dev);
                            com_release(dev);
                            if !id.is_empty() && !name.is_empty() {
                                let is_def = default_id.as_deref() == Some(id.as_str());
                                let is_vc = is_virtual_cable_name(&name);
                                out.push(AudioEndpointInfo {
                                    id,
                                    name,
                                    is_default: is_def,
                                    is_virtual_cable: is_vc,
                                });
                            }
                        }
                    }
                }
                com_release(coll);
            }
            com_release(enumerator);
            out
        }
    }

    pub fn list_capture_devices() -> Vec<AudioEndpointInfo> {
        list_endpoints_for_flow(E_CAPTURE)
    }

    pub fn list_render_devices() -> Vec<AudioEndpointInfo> {
        list_endpoints_for_flow(E_RENDER)
    }

    pub fn get_default_capture_id() -> Option<String> {
        let _com = ComGuard::init();
        unsafe {
            let enumerator = create_enumerator().ok()?;
            let id = get_default_id_for_flow_role(enumerator, E_CAPTURE, E_CONSOLE);
            com_release(enumerator);
            id
        }
    }

    pub fn get_default_communications_capture_id() -> Option<String> {
        let _com = ComGuard::init();
        unsafe {
            let enumerator = create_enumerator().ok()?;
            let id = get_default_id_for_flow_role(enumerator, E_CAPTURE, E_COMMUNICATIONS);
            com_release(enumerator);
            id
        }
    }

    pub fn get_default_render_id() -> Option<String> {
        let _com = ComGuard::init();
        unsafe {
            let enumerator = create_enumerator().ok()?;
            let id = get_default_id_for_flow_role(enumerator, E_RENDER, E_CONSOLE);
            com_release(enumerator);
            id
        }
    }

    pub fn get_default_communications_render_id() -> Option<String> {
        let _com = ComGuard::init();
        unsafe {
            let enumerator = create_enumerator().ok()?;
            let id = get_default_id_for_flow_role(enumerator, E_RENDER, E_COMMUNICATIONS);
            com_release(enumerator);
            id
        }
    }

    /// Переключает аудиоустройство по умолчанию в Windows (для Console, Multimedia и Communications)
    /// через `IPolicyConfig::SetDefaultEndpoint`.
    pub fn set_default_endpoint(device_id: &str) -> Result<(), String> {
        if device_id.trim().is_empty() {
            return Err("Пустой ID аудиоустройства".to_string());
        }
        let _com = ComGuard::init();
        let wide_id = to_wide_null(device_id);

        unsafe {
            let mut pc: *mut c_void = ptr::null_mut();
            let hr = CoCreateInstance(
                &CLSID_POLICY_CONFIG_CLIENT,
                ptr::null_mut(),
                CLSCTX_ALL,
                &IID_IPOLICY_CONFIG,
                &mut pc,
            );
            if hr >= 0 && !pc.is_null() {
                let vtbl = *(pc as *const *const IPolicyConfigVtbl);
                let r0 = ((*vtbl).set_default_endpoint)(pc, wide_id.as_ptr(), E_CONSOLE);
                let r1 = ((*vtbl).set_default_endpoint)(pc, wide_id.as_ptr(), E_MULTIMEDIA);
                let r2 = ((*vtbl).set_default_endpoint)(pc, wide_id.as_ptr(), E_COMMUNICATIONS);
                com_release(pc);
                if r0 >= 0 && r1 >= 0 && r2 >= 0 {
                    return Ok(());
                }
                return Err(format!(
                    "IPolicyConfig::SetDefaultEndpoint вернул ошибки: 0x{:08X}, 0x{:08X}, 0x{:08X}",
                    r0 as u32, r1 as u32, r2 as u32
                ));
            }

            // Fallback: IPolicyConfigVista
            let mut pcv: *mut c_void = ptr::null_mut();
            let hr2 = CoCreateInstance(
                &CLSID_POLICY_CONFIG_CLIENT,
                ptr::null_mut(),
                CLSCTX_ALL,
                &IID_IPOLICY_CONFIG_VISTA,
                &mut pcv,
            );
            if hr2 >= 0 && !pcv.is_null() {
                let vtbl = *(pcv as *const *const IPolicyConfigVistaVtbl);
                let r0 = ((*vtbl).set_default_endpoint)(pcv, wide_id.as_ptr(), E_CONSOLE);
                let r1 = ((*vtbl).set_default_endpoint)(pcv, wide_id.as_ptr(), E_MULTIMEDIA);
                let r2 = ((*vtbl).set_default_endpoint)(pcv, wide_id.as_ptr(), E_COMMUNICATIONS);
                com_release(pcv);
                if r0 >= 0 && r1 >= 0 && r2 >= 0 {
                    return Ok(());
                }
                return Err(format!(
                    "IPolicyConfigVista::SetDefaultEndpoint вернул ошибки: 0x{:08X}, 0x{:08X}, 0x{:08X}",
                    r0 as u32, r1 as u32, r2 as u32
                ));
            }

            Err(format!(
                "Не удалось получить IPolicyConfig (hr=0x{:08X}, hr2=0x{:08X})",
                hr as u32, hr2 as u32
            ))
        }
    }

    fn make_f32_format() -> WaveFormatEx {
        WaveFormatEx {
            w_format_tag: WAVE_FORMAT_IEEE_FLOAT,
            n_channels: 1,
            n_samples_per_sec: TARGET_SR,
            n_avg_bytes_per_sec: TARGET_SR * 4,
            n_block_align: 4,
            w_bits_per_sample: 32,
            cb_size: 0,
        }
    }

    fn make_i16_format() -> WaveFormatEx {
        WaveFormatEx {
            w_format_tag: WAVE_FORMAT_PCM,
            n_channels: 1,
            n_samples_per_sec: TARGET_SR,
            n_avg_bytes_per_sec: TARGET_SR * 2,
            n_block_align: 2,
            w_bits_per_sample: 16,
            cb_size: 0,
        }
    }

    unsafe fn open_audio_client(
        device_id: &str,
        buf_duration_100ns: i64,
    ) -> Result<(*mut c_void, bool, u32), String> {
        let enumerator = create_enumerator()?;
        let evtbl = *(enumerator as *const *const IMMDeviceEnumeratorVtbl);
        let wide_id = to_wide_null(device_id);

        let mut dev: *mut c_void = ptr::null_mut();
        let hr = ((*evtbl).get_device)(enumerator, wide_id.as_ptr(), &mut dev);
        com_release(enumerator);
        if hr < 0 || dev.is_null() {
            return Err(format!("{} (0x{:08X})", super::explain_wasapi_hr(hr), hr as u32));
        }

        let dvtbl = *(dev as *const *const IMMDeviceVtbl);
        let mut client: *mut c_void = ptr::null_mut();
        let hr = ((*dvtbl).activate)(dev, &IID_IAUDIO_CLIENT, CLSCTX_ALL, ptr::null_mut(), &mut client);
        com_release(dev);
        if hr < 0 || client.is_null() {
            return Err(format!("{} (Activate 0x{:08X})", super::explain_wasapi_hr(hr), hr as u32));
        }

        let cvtbl = *(client as *const *const IAudioClientVtbl);
        let flags = AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY;

        let fmt_f32 = make_f32_format();
        let hr_f32 = ((*cvtbl).initialize)(
            client,
            AUDCLNT_SHAREMODE_SHARED,
            flags,
            buf_duration_100ns,
            0,
            &fmt_f32,
            ptr::null(),
        );

        let is_float = if hr_f32 >= 0 {
            true
        } else {
            let fmt_i16 = make_i16_format();
            let hr_i16 = ((*cvtbl).initialize)(
                client,
                AUDCLNT_SHAREMODE_SHARED,
                flags,
                buf_duration_100ns,
                0,
                &fmt_i16,
                ptr::null(),
            );
            if hr_i16 < 0 {
                com_release(client);
                return Err(format!(
                    "{} (f32=0x{:08X}, i16=0x{:08X})",
                    super::explain_wasapi_hr(hr_i16), hr_f32 as u32, hr_i16 as u32
                ));
            }
            false
        };

        let mut buf_frames: u32 = 0;
        let _ = ((*cvtbl).get_buffer_size)(client, &mut buf_frames);
        Ok((client, is_float, buf_frames.max(480)))
    }

    /// Прямой WASAPI-захват с физического микрофона (48 кГц моно, f32/i16).
    pub struct WasapiCapture {
        _com: ComGuard,
        client: *mut c_void,
        capture: *mut c_void,
        is_float: bool,
    }

    impl WasapiCapture {
        pub fn open(device_id: &str) -> Result<Self, String> {
            let com = ComGuard::init();
            unsafe {
                // 100 мс буфер захвата (1_000_000 * 100 нс): 0 доп. задержки, но защита от потерь пакетов при фризах CS2
                let (client, is_float, _buf_frames) = open_audio_client(device_id, 1_000_000)?;
                let cvtbl = *(client as *const *const IAudioClientVtbl);
                let mut capture: *mut c_void = ptr::null_mut();
                let hr = ((*cvtbl).get_service)(client, &IID_IAUDIO_CAPTURE_CLIENT, &mut capture);
                if hr < 0 || capture.is_null() {
                    com_release(client);
                    return Err(format!("GetService(IAudioCaptureClient) failed: 0x{:08X}", hr as u32));
                }
                let hr_start = ((*cvtbl).start)(client);
                if hr_start < 0 {
                    com_release(capture);
                    com_release(client);
                    return Err(format!("WasapiCapture::Start failed: 0x{:08X}", hr_start as u32));
                }
                Ok(Self {
                    _com: com,
                    client,
                    capture,
                    is_float,
                })
            }
        }

        /// Считывает все доступные пакеты микрофона в `dst` (48 кГц моно `f32`).
        pub fn read_into(&mut self, dst: &mut Vec<f32>) -> Result<usize, i32> {
            let mut total = 0usize;
            unsafe {
                let cap_vtbl = *(self.capture as *const *const IAudioCaptureClientVtbl);
                loop {
                    let mut pkt_frames: u32 = 0;
                    let hr_pkt = ((*cap_vtbl).get_next_packet_size)(self.capture, &mut pkt_frames);
                    if hr_pkt < 0 {
                        return Err(hr_pkt);
                    }
                    if pkt_frames == 0 {
                        break;
                    }

                    let mut data_ptr: *mut u8 = ptr::null_mut();
                    let mut num_frames: u32 = 0;
                    let mut flags: u32 = 0;
                    let hr = ((*cap_vtbl).get_buffer)(
                        self.capture,
                        &mut data_ptr,
                        &mut num_frames,
                        &mut flags,
                        ptr::null_mut(),
                        ptr::null_mut(),
                    );
                    if hr < 0 {
                        return Err(hr);
                    }

                    let n = num_frames as usize;
                    if n > 0 {
                        if (flags & AUDCLNT_BUFFERFLAGS_SILENT) != 0 || data_ptr.is_null() {
                            dst.extend(std::iter::repeat(0.0f32).take(n));
                        } else if self.is_float {
                            let bytes = std::slice::from_raw_parts(data_ptr, n * 4);
                            for b in bytes.chunks_exact(4) {
                                dst.push(f32::from_le_bytes([b[0], b[1], b[2], b[3]]));
                            }
                        } else {
                            let bytes = std::slice::from_raw_parts(data_ptr, n * 2);
                            for b in bytes.chunks_exact(2) {
                                dst.push(i16::from_le_bytes([b[0], b[1]]) as f32 / 32768.0);
                            }
                        }
                        total += n;
                    }

                    let _ = ((*cap_vtbl).release_buffer)(self.capture, num_frames);
                }
            }
            Ok(total)
        }
    }

    impl Drop for WasapiCapture {
        fn drop(&mut self) {
            unsafe {
                if !self.client.is_null() {
                    let cvtbl = *(self.client as *const *const IAudioClientVtbl);
                    let _ = ((*cvtbl).stop)(self.client);
                }
                com_release(self.capture);
                com_release(self.client);
            }
        }
    }

    /// Прямой WASAPI-вывод в `CABLE Input` / наушники (48 кГц моно, f32/i16)
    /// с плавной беспороговой PLL-компенсацией дрейфа кварца (без щелчков и без underrun!).
    pub struct WasapiRender {
        _com: ComGuard,
        client: *mut c_void,
        render: *mut c_void,
        is_float: bool,
        buffer_frames: u32,
        last_sample: f32,
        scratch: Vec<f32>,
    }

    impl WasapiRender {
        pub fn open(device_id: &str) -> Result<Self, String> {
            let com = ComGuard::init();
            unsafe {
                // 100 мс выходной буфер (1_000_000 * 100 нс) с 25-мс (1200 фреймов) предзаполнением
                let (client, is_float, buffer_frames) = open_audio_client(device_id, 1_000_000)?;
                let cvtbl = *(client as *const *const IAudioClientVtbl);
                let mut render: *mut c_void = ptr::null_mut();
                let hr = ((*cvtbl).get_service)(client, &IID_IAUDIO_RENDER_CLIENT, &mut render);
                if hr < 0 || render.is_null() {
                    com_release(client);
                    return Err(format!(
                        "GetService(IAudioRenderClient) failed: 0x{:08X}",
                        hr as u32
                    ));
                }

                // Предзаполняем 10 мс тишины (480 сэмплов) — минимальная задержка при стабильной работе CABLE Input
                let rvtbl = *(render as *const *const IAudioRenderClientVtbl);
                let prefill = 480u32.min(buffer_frames / 2);
                let mut dst_ptr: *mut u8 = ptr::null_mut();
                if ((*rvtbl).get_buffer)(render, prefill, &mut dst_ptr) >= 0 && !dst_ptr.is_null() {
                    let byte_len = (prefill as usize) * if is_float { 4 } else { 2 };
                    ptr::write_bytes(dst_ptr, 0, byte_len);
                    let _ = ((*rvtbl).release_buffer)(render, prefill, 0);
                }

                let hr_start = ((*cvtbl).start)(client);
                if hr_start < 0 {
                    com_release(render);
                    com_release(client);
                    return Err(format!(
                        "WasapiRender::Start failed: 0x{:08X}",
                        hr_start as u32
                    ));
                }

                Ok(Self {
                    _com: com,
                    client,
                    render,
                    is_float,
                    buffer_frames,
                    last_sample: 0.0,
                    scratch: Vec::with_capacity(2048),
                })
            }
        }

        pub fn padding_frames(&self) -> Result<u32, i32> {
            unsafe {
                let cvtbl = *(self.client as *const *const IAudioClientVtbl);
                let mut pad: u32 = 0;
                let hr = ((*cvtbl).get_current_padding)(self.client, &mut pad);
                if hr < 0 {
                    Err(hr)
                } else {
                    Ok(pad)
                }
            }
        }

        /// Записывает сэмплы с плавной линейной PLL-подстройкой тактовых частот:
        /// - при `pad > 36 мс` (1728 фреймов): плавно сжимает пакет на 4–8 сэмплов (без щелчка!);
        /// - при `pad < 14 мс` (672 фрейма): плавно растягивает пакет на 4–12 сэмплов (защита от опустошения CABLE Input!).
        /// Возвращает `Ok(drift_adjusted)` (> 0, если сработала подстройка дрейфа).
        pub fn write_samples(&mut self, samples: &[f32]) -> Result<usize, i32> {
            if samples.is_empty() {
                return Ok(0);
            }
            let pad = self.padding_frames()?;
            let free = self.buffer_frames.saturating_sub(pad) as usize;
            if free == 0 {
                return Ok(samples.len());
            }

            let in_len = samples.len();
            let mut drift_events = 0usize;

            // Целевое окно наполнения: 7..20 мс (336..960 фреймов @ 48 кГц) — вдвое ниже задержка без щелчков
            let desired_len = if pad > 1344 && in_len >= 96 {
                drift_events = 1;
                in_len - 8
            } else if pad > 960 && in_len >= 96 {
                drift_events = 1;
                in_len - 4
            } else if pad < 192 && in_len >= 96 {
                drift_events = 1;
                in_len + 12
            } else if pad < 336 && in_len >= 96 {
                drift_events = 1;
                in_len + 4
            } else {
                in_len
            };

            let src_slice: &[f32] = if desired_len != in_len {
                self.scratch.clear();
                self.scratch.reserve(desired_len);
                let prev = self.last_sample;
                let ratio = (in_len as f64) / (desired_len as f64);
                for o in 0..desired_len {
                    let pos = ((o as f64) + 0.5) * ratio - 0.5;
                    let i0 = pos.floor() as isize;
                    let frac = (pos - (i0 as f64)) as f32;
                    let s0 = if i0 < 0 {
                        prev
                    } else {
                        samples[(i0 as usize).min(in_len - 1)]
                    };
                    let s1 = samples[((i0 + 1).max(0) as usize).min(in_len - 1)];
                    self.scratch.push(s0 + (s1 - s0) * frac);
                }
                &self.scratch
            } else {
                samples
            };

            let to_write = src_slice.len().min(free);
            if to_write == 0 {
                return Ok(in_len);
            }
            if to_write < src_slice.len() {
                drift_events = drift_events.max(1);
            }

            unsafe {
                let rvtbl = *(self.render as *const *const IAudioRenderClientVtbl);
                let mut dst_ptr: *mut u8 = ptr::null_mut();
                let hr = ((*rvtbl).get_buffer)(self.render, to_write as u32, &mut dst_ptr);
                if hr < 0 {
                    return Err(hr);
                }
                if !dst_ptr.is_null() {
                    if self.is_float {
                        let out = std::slice::from_raw_parts_mut(dst_ptr, to_write * 4);
                        for (i, &s) in src_slice[..to_write].iter().enumerate() {
                            let bytes = s.clamp(-1.0, 1.0).to_le_bytes();
                            out[i * 4..i * 4 + 4].copy_from_slice(&bytes);
                        }
                    } else {
                        let out = std::slice::from_raw_parts_mut(dst_ptr, to_write * 2);
                        for (i, &s) in src_slice[..to_write].iter().enumerate() {
                            let pcm = (s.clamp(-1.0, 1.0) * 32767.0).round() as i16;
                            let bytes = pcm.to_le_bytes();
                            out[i * 2..i * 2 + 2].copy_from_slice(&bytes);
                        }
                    }
                }
                let hr_rel = ((*rvtbl).release_buffer)(self.render, to_write as u32, 0);
                if hr_rel < 0 {
                    return Err(hr_rel);
                }
            }
            self.last_sample = src_slice[to_write - 1];
            Ok(drift_events)
        }
    }

    impl Drop for WasapiRender {
        fn drop(&mut self) {
            unsafe {
                if !self.client.is_null() {
                    let cvtbl = *(self.client as *const *const IAudioClientVtbl);
                    let _ = ((*cvtbl).stop)(self.client);
                }
                com_release(self.render);
                com_release(self.client);
            }
        }
    }
}

#[cfg(windows)]
pub use win_impl::{
    get_default_capture_id, get_default_communications_capture_id,
    get_default_communications_render_id, get_default_render_id, list_capture_devices,
    list_render_devices, set_default_endpoint, WasapiCapture, WasapiRender,
};

#[cfg(not(windows))]
pub fn list_capture_devices() -> Vec<AudioEndpointInfo> { Vec::new() }
#[cfg(not(windows))]
pub fn list_render_devices() -> Vec<AudioEndpointInfo> { Vec::new() }
#[cfg(not(windows))]
pub fn get_default_capture_id() -> Option<String> { None }
#[cfg(not(windows))]
pub fn get_default_communications_capture_id() -> Option<String> { None }
#[cfg(not(windows))]
pub fn get_default_render_id() -> Option<String> { None }
#[cfg(not(windows))]
pub fn get_default_communications_render_id() -> Option<String> { None }
#[cfg(not(windows))]
pub fn set_default_endpoint(_device_id: &str) -> Result<(), String> {
    Err("Поддерживается только на Windows".to_string())
}

/// Находит пару устройств VB-Audio Virtual Cable: `(CABLE Input [Render], CABLE Output [Capture])`.
pub fn find_vbcable_endpoints() -> Option<(AudioEndpointInfo, AudioEndpointInfo)> {
    let renders = list_render_devices();
    let captures = list_capture_devices();

    let cable_in = renders
        .into_iter()
        .find(|d| {
            let low = d.name.to_ascii_lowercase();
            low.contains("cable input") || (low.contains("vb-audio") && low.contains("input"))
        })?;
    let cable_out = captures
        .into_iter()
        .find(|d| {
            let low = d.name.to_ascii_lowercase();
            low.contains("cable output") || (low.contains("vb-audio") && low.contains("output"))
        })?;

    Some((cable_in, cable_out))
}

/// Возвращает список только реальных физических микрофонов (исключая виртуальный кабель,
/// чтобы предотвратить акустическую петлю).
pub fn list_physical_microphones() -> Vec<AudioEndpointInfo> {
    list_capture_devices()
        .into_iter()
        .filter(|d| !d.is_virtual_cable)
        .collect()
}

/// Выбирает лучший физический микрофон:
/// 1. сохранённый `saved_id`, если он сейчас подключён;
/// 2. текущий микрофон Windows по умолчанию, если он физический;
/// 3. первый активный физический микрофон.
pub fn pick_real_microphone(saved_id: Option<&str>) -> Option<AudioEndpointInfo> {
    let mics = list_physical_microphones();
    if let Some(sid) = saved_id {
        if let Some(found) = mics.iter().find(|m| m.id == sid) {
            return Some(found.clone());
        }
    }
    mics.iter()
        .find(|m| m.is_default)
        .or_else(|| mics.first())
        .cloned()
}

/// Возвращает `true`, если виртуальный кабель (CABLE Output) сейчас стоит микрофоном по умолчанию
/// хотя бы в одной из ролей Windows (`Console` или `Communications`, которую использует Discord).
pub fn is_virtual_cable_default_capture() -> bool {
    let captures = list_capture_devices();
    let def_console = get_default_capture_id();
    let def_comm = get_default_communications_capture_id();
    captures.iter().any(|d| {
        d.is_virtual_cable
            && (def_console.as_deref() == Some(d.id.as_str())
                || def_comm.as_deref() == Some(d.id.as_str()))
    })
}

/// Проверяет, не осталось ли устройство вывода (наушники/колонки) случайно на `CABLE Input`
/// после установки VB-Cable, и если да — автоматически возвращает реальные наушники/динамики.
pub fn ensure_real_playback_default() -> Option<String> {
    let renders = list_render_devices();
    let def_console = get_default_render_id();
    let def_comm = get_default_communications_render_id();
    let playback_is_cable = renders.iter().any(|d| {
        d.is_virtual_cable
            && (def_console.as_deref() == Some(d.id.as_str())
                || def_comm.as_deref() == Some(d.id.as_str()))
    });
    if !playback_is_cable {
        return None;
    }
    let real_out = renders.into_iter().find(|d| !d.is_virtual_cable)?;
    if set_default_endpoint(&real_out.id).is_ok() {
        Some(real_out.name)
    } else {
        None
    }
}
