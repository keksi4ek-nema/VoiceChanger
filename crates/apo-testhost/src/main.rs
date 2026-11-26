use std::f32::consts::PI;
use std::ffi::c_void;
use std::io::{self, BufRead, Write};
use std::mem::ManuallyDrop;
use std::os::windows::ffi::OsStrExt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use apo_ipc::{ApoMode, ShmServer, DEFAULT_SHM_FILE_PATH};
use windows::core::{implement, s, ComObject, Error, Interface, Result, GUID, HRESULT, PCWSTR};
use windows::Win32::Foundation::{BOOL, E_FAIL, E_POINTER, FreeLibrary, S_OK};
use windows::Win32::Media::Audio::Apo::{
    IAudioMediaType, IAudioMediaType_Impl, IAudioProcessingObject,
    IAudioProcessingObjectConfiguration, IAudioProcessingObjectRT, IAudioSystemEffects,
    IAudioSystemEffects2, APO_BUFFER_FLAGS, APO_CONNECTION_BUFFER_TYPE_EXTERNAL,
    APO_CONNECTION_DESCRIPTOR, APO_CONNECTION_PROPERTY, BUFFER_VALID, UNCOMPRESSEDAUDIOFORMAT,
};
use windows::Win32::Media::Audio::WAVEFORMATEX;
use windows::Win32::System::Com::{
    CoInitializeEx, CoTaskMemFree, CoUninitialize, IClassFactory, COINIT_MULTITHREADED,
};
use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};

const CLSID_VOICECHANGE_APO: GUID =
    GUID::from_u128(0x8F4B9A12_3D6E_4C81_9E2B_71A5C0D4E890);

const KSDATAFORMAT_SUBTYPE_IEEE_FLOAT: GUID =
    GUID::from_u128(0x00000003_0000_0010_8000_00aa00389b71);

type DllGetClassObjectFn =
    unsafe extern "system" fn(*const GUID, *const GUID, *mut *mut c_void) -> HRESULT;
type DllCanUnloadNowFn = unsafe extern "system" fn() -> HRESULT;

#[implement(IAudioMediaType)]
struct TestAudioMediaType {
    fmt: UNCOMPRESSEDAUDIOFORMAT,
    wfx: WAVEFORMATEX,
}

impl TestAudioMediaType {
    fn new_f32(sample_rate: u32, channels: u32) -> IAudioMediaType {
        let block_align = (channels * 4) as u16;
        let fmt = UNCOMPRESSEDAUDIOFORMAT {
            guidFormatType: KSDATAFORMAT_SUBTYPE_IEEE_FLOAT,
            dwSamplesPerFrame: channels,
            dwBytesPerSampleContainer: 4,
            dwValidBitsPerSample: 32,
            fFramesPerSecond: sample_rate as f32,
            dwChannelMask: if channels == 1 { 0x4 } else { 0x3 },
        };
        let wfx = WAVEFORMATEX {
            wFormatTag: 3,
            nChannels: channels as u16,
            nSamplesPerSec: sample_rate,
            nAvgBytesPerSec: sample_rate * block_align as u32,
            nBlockAlign: block_align,
            wBitsPerSample: 32,
            cbSize: 0,
        };
        ComObject::new(Self { fmt, wfx }).to_interface()
    }
}

#[allow(non_snake_case)]
impl IAudioMediaType_Impl for TestAudioMediaType_Impl {
    fn IsCompressedFormat(&self) -> Result<BOOL> {
        Ok(BOOL(0))
    }

    fn IsEqual(&self, _piaudiotype: Option<&IAudioMediaType>) -> Result<u32> {
        Ok(0)
    }

    fn GetAudioFormat(&self) -> *mut WAVEFORMATEX {
        &self.wfx as *const WAVEFORMATEX as *mut WAVEFORMATEX
    }

    fn GetUncompressedAudioFormat(
        &self,
        puncompressedaudioformat: *mut UNCOMPRESSEDAUDIOFORMAT,
    ) -> Result<()> {
        if puncompressedaudioformat.is_null() {
            return Err(Error::from(E_POINTER));
        }
        unsafe {
            *puncompressedaudioformat = self.fmt;
        }
        Ok(())
    }
}

fn resolve_dll_path() -> PathBuf {
    for arg in std::env::args().skip(1) {
        if !arg.starts_with("--") {
            return PathBuf::from(arg);
        }
    }
    let mut exe_dir = std::env::current_exe().expect("Не удалось определить путь к exe");
    exe_dir.pop();
    exe_dir.join("voicechange_apo.dll")
}

/// Живой режим для проверки реального микрофона через audiodg.exe (Discord / Windows).
fn run_live_mode() -> Result<()> {
    println!("============================================================");
    println!(" VoIceChange Manager — Живой тест APO (реальный микрофон)");
    println!("============================================================");
    println!("Поднимаем Shared Memory ({})...", DEFAULT_SHM_FILE_PATH);

    let shm_server = Arc::new(ShmServer::create_default()?);
    shm_server.set_mode(ApoMode::Bypass);

    let running = Arc::new(AtomicBool::new(true));
    let effect_slot = Arc::new(AtomicU32::new(1));

    let srv_worker = Arc::clone(&shm_server);
    let run_worker = Arc::clone(&running);
    let slot_worker = Arc::clone(&effect_slot);

    let worker = thread::spawn(move || {
        let mut buf = vec![0.0f32; 4096];
        let mut echo_delay = vec![0.0f32; 48_000 * 2];
        let mut echo_pos: usize = 0;
        let mut ring_phase: f32 = 0.0;

        while run_worker.load(Ordering::Relaxed) {
            srv_worker.tick_heartbeat();
            let (sr, ch) = srv_worker.audio_format();
            let sample_rate = sr.max(8_000) as f32;
            let channels = ch.clamp(1, 8) as usize;
            let slot = slot_worker.load(Ordering::Relaxed);

            let n = srv_worker.read_mic_samples(&mut buf);
            if n > 0 {
                match slot {
                    2 => {
                        let frames = n / channels;
                        let phase_inc = 2.0 * PI * 90.0 / sample_rate;
                        for f in 0..frames {
                            let carrier = ring_phase.sin();
                            ring_phase += phase_inc;
                            if ring_phase > 2.0 * PI {
                                ring_phase -= 2.0 * PI;
                            }
                            let base = f * channels;
                            for c in 0..channels {
                                buf[base + c] *= carrier;
                            }
                        }
                    }
                    3 => {
                        for s in &mut buf[..n] {
                            *s *= 0.35;
                        }
                    }
                    4 => {
                        let delay_samples = ((sample_rate * 0.120) as usize * channels)
                            .clamp(channels, echo_delay.len());
                        for sample in &mut buf[..n] {
                            let delayed = echo_delay[echo_pos];
                            let out = (*sample + delayed * 0.45).clamp(-1.0, 1.0);
                            echo_delay[echo_pos] = out;
                            *sample = out;
                            echo_pos += 1;
                            if echo_pos >= delay_samples {
                                echo_pos = 0;
                            }
                        }
                    }
                    _ => {}
                }
                srv_worker.write_processed_samples(&buf[..n]);
            } else {
                thread::sleep(Duration::from_millis(2));
            }
        }
    });

    println!("\nКоманды (введи цифру/букву и нажми Enter):");
    println!("  [1] Оригинал (Bypass — слот 1)");
    println!("  [2] Тест-эффект: Робот (Ring Mod 90 Гц)");
    println!("  [3] Тест-эффект: Тихий голос (Gain x0.35)");
    println!("  [4] Тест-эффект: Эхо (120 мс)");
    println!("  [s] Показать статистику связи с audiodg.exe");
    println!("  [q] Выход (микрофон вернётся в оригинал автоматически)\n");

    let stdin = io::stdin();
    let mut lines = stdin.lock().lines();

    loop {
        print!("slot [1-4 | s | q]> ");
        let _ = io::stdout().flush();

        let Some(Ok(line)) = lines.next() else {
            break;
        };
        match line.trim() {
            "1" => {
                effect_slot.store(1, Ordering::Release);
                shm_server.set_mode(ApoMode::Bypass);
                println!("-> Активен Слот 1: Оригинал (Bypass)");
            }
            "2" => {
                effect_slot.store(2, Ordering::Release);
                shm_server.set_mode(ApoMode::Active);
                println!("-> Активен Слот 2: Робот (Ring Mod 90 Гц)");
            }
            "3" => {
                effect_slot.store(3, Ordering::Release);
                shm_server.set_mode(ApoMode::Active);
                println!("-> Активен Слот 3: Тихий голос (Gain x0.35)");
            }
            "4" => {
                effect_slot.store(4, Ordering::Release);
                shm_server.set_mode(ApoMode::Active);
                println!("-> Активен Слот 4: Эхо (120 мс)");
            }
            "s" | "S" | "ы" | "Ы" => {
                let d = shm_server.diagnostics();
                println!(
                    "Статистика: формат={} Гц / {} кан., режим={:?}, вызовов APO={}, overruns={}, underruns={}",
                    d.sample_rate, d.channels, d.mode, d.apo_callbacks, d.overruns, d.underruns
                );
                if d.apo_callbacks == 0 {
                    println!("Подсказка: вызовов APO пока 0 — проверь `apo-ctl.exe diag`, чтобы увидеть лог audiodg.exe.");
                }
            }
            "q" | "Q" | "й" | "Й" => break,
            "" => {}
            other => println!("Неизвестная команда: '{}'. Введи 1, 2, 3, 4, s или q.", other),
        }
    }

    shm_server.set_mode(ApoMode::Bypass);
    running.store(false, Ordering::Release);
    let _ = worker.join();
    println!("Сервер остановлен, микрофон работает в штатном режиме.");
    Ok(())
}

fn run_offline_tests() -> Result<()> {
    let dll_path = resolve_dll_path();
    println!("[1/6] Поднимаем Shared Memory сервер: {}", DEFAULT_SHM_FILE_PATH);
    let shm_server = Arc::new(ShmServer::create_default()?);

    unsafe {
        CoInitializeEx(None, COINIT_MULTITHREADED).ok()?;

        println!("[2/6] Загружаем COM DLL: {}", dll_path.display());
        let wide_path: Vec<u16> = dll_path
            .as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        let hmodule = LoadLibraryW(PCWSTR(wide_path.as_ptr()))?;

        let get_class_obj_raw =
            GetProcAddress(hmodule, s!("DllGetClassObject")).ok_or_else(|| Error::from(E_FAIL))?;
        let can_unload_raw =
            GetProcAddress(hmodule, s!("DllCanUnloadNow")).ok_or_else(|| Error::from(E_FAIL))?;

        let dll_get_class_object: DllGetClassObjectFn = std::mem::transmute(get_class_obj_raw);
        let dll_can_unload_now: DllCanUnloadNowFn = std::mem::transmute(can_unload_raw);

        let mut factory_ptr: *mut c_void = std::ptr::null_mut();
        dll_get_class_object(&CLSID_VOICECHANGE_APO, &IClassFactory::IID, &mut factory_ptr).ok()?;
        let factory = IClassFactory::from_raw(factory_ptr);

        let apo: IAudioProcessingObject = factory.CreateInstance(None)?;
        let apo_cfg: IAudioProcessingObjectConfiguration = apo.cast()?;
        let apo_rt: IAudioProcessingObjectRT = apo.cast()?;
        let fx1: IAudioSystemEffects = apo.cast()?;
        let fx2: IAudioSystemEffects2 = apo.cast()?;
        drop(fx1);
        drop(fx2);
        drop(factory);

        let props_ptr = apo.GetRegistrationProperties()?;
        assert_eq!((*props_ptr).u32NumAPOInterfaces, 5);
        CoTaskMemFree(Some(props_ptr as *const c_void));

        let sample_rate = 48_000u32;
        let channels = 2u32;
        let frames_per_quantum = 480u32;
        let samples_per_quantum = (frames_per_quantum * channels) as usize;

        let in_type = TestAudioMediaType::new_f32(sample_rate, channels);
        let out_type = TestAudioMediaType::new_f32(sample_rate, channels);
        let supported = apo.IsInputFormatSupported(Some(&out_type), Some(&in_type))?;
        drop(supported);

        let mut in_buf = vec![0.0f32; samples_per_quantum];
        let mut out_buf = vec![0.0f32; samples_per_quantum];

        let in_desc = APO_CONNECTION_DESCRIPTOR {
            Type: APO_CONNECTION_BUFFER_TYPE_EXTERNAL,
            pBuffer: in_buf.as_mut_ptr() as usize,
            u32MaxFrameCount: frames_per_quantum,
            pFormat: ManuallyDrop::new(Some(in_type)),
            u32Signature: 0x434F_4E4E,
        };
        let out_desc = APO_CONNECTION_DESCRIPTOR {
            Type: APO_CONNECTION_BUFFER_TYPE_EXTERNAL,
            pBuffer: out_buf.as_mut_ptr() as usize,
            u32MaxFrameCount: frames_per_quantum,
            pFormat: ManuallyDrop::new(Some(out_type)),
            u32Signature: 0x434F_4E4E,
        };

        let in_desc_ptr: *const APO_CONNECTION_DESCRIPTOR = &in_desc;
        let out_desc_ptr: *const APO_CONNECTION_DESCRIPTOR = &out_desc;
        apo_cfg.LockForProcess(&[in_desc_ptr], &[out_desc_ptr])?;

        let in_prop = APO_CONNECTION_PROPERTY {
            pBuffer: in_buf.as_mut_ptr() as usize,
            u32ValidFrameCount: frames_per_quantum,
            u32BufferFlags: BUFFER_VALID,
            u32Signature: 0x4150_4F50,
        };
        let mut out_prop = APO_CONNECTION_PROPERTY {
            pBuffer: out_buf.as_mut_ptr() as usize,
            u32ValidFrameCount: 0,
            u32BufferFlags: APO_BUFFER_FLAGS::default(),
            u32Signature: 0x4150_4F50,
        };
        let in_prop_ptr: *const APO_CONNECTION_PROPERTY = &in_prop;
        let mut out_prop_ptr: *mut APO_CONNECTION_PROPERTY = &mut out_prop;

        let fill_sine = |buf: &mut [f32], phase: &mut f32| {
            for frame in 0..frames_per_quantum as usize {
                let v = (*phase * 2.0 * PI * 440.0 / sample_rate as f32).sin() * 0.8;
                *phase += 1.0;
                buf[frame * 2] = v;
                buf[frame * 2 + 1] = v;
            }
        };

        // --- ТЕСТ 1: Режим Bypass ---
        println!("[3/6] Тест 1: Режим Bypass (ожидаем побитовое совпадение)...");
        shm_server.set_mode(ApoMode::Bypass);
        let mut phase = 0.0f32;
        fill_sine(&mut in_buf, &mut phase);
        apo_rt.APOProcess(1, &in_prop_ptr, 1, &mut out_prop_ptr);
        assert_eq!(out_prop.u32ValidFrameCount, frames_per_quantum);
        assert_eq!(in_buf, out_buf, "Ошибка: выход в режиме Bypass не совпал со входом!");
        println!("      OK: Оригинальный сигнал прошёл без искажений.");

        // --- ТЕСТ 2: Активный режим ---
        println!("[4/6] Тест 2: Активный режим (Shared Memory IPC + кроссфейд + DSP x0.25)...");
        let worker_running = Arc::new(AtomicBool::new(true));
        let worker_alive = Arc::new(AtomicBool::new(true));
        let srv_clone = Arc::clone(&shm_server);
        let run_flag = Arc::clone(&worker_running);
        let alive_flag = Arc::clone(&worker_alive);

        let worker = thread::spawn(move || {
            let mut local = vec![0.0f32; samples_per_quantum];
            while run_flag.load(Ordering::Relaxed) {
                if alive_flag.load(Ordering::Relaxed) {
                    srv_clone.tick_heartbeat();
                    let n = srv_clone.read_mic_samples(&mut local);
                    if n > 0 {
                        for s in &mut local[..n] {
                            *s *= 0.25;
                        }
                        srv_clone.write_processed_samples(&local[..n]);
                    }
                }
                thread::sleep(Duration::from_millis(2));
            }
        });

        shm_server.set_mode(ApoMode::Active);
        let mut processed_matched = false;
        for _quantum in 0..18 {
            fill_sine(&mut in_buf, &mut phase);
            apo_rt.APOProcess(1, &in_prop_ptr, 1, &mut out_prop_ptr);
            thread::sleep(Duration::from_millis(10));

            let max_in = in_buf.iter().copied().fold(0.0f32, f32::max);
            let max_out = out_buf.iter().copied().fold(0.0f32, f32::max);
            if (max_out - max_in * 0.25).abs() < 0.02 {
                processed_matched = true;
            }
        }
        assert!(
            processed_matched,
            "Ошибка: обработанный сигнал из Shared Memory не вернулся в APO!"
        );
        println!("      OK: Сигнал успешно прошёл круг APO -> Engine -> APO.");

        // --- ТЕСТ 3: Режим In-Place ---
        println!("[5/6] Тест 3: Режим In-Place (in_buffer == out_buffer)...");
        let mut inplace_prop = APO_CONNECTION_PROPERTY {
            pBuffer: in_buf.as_mut_ptr() as usize,
            u32ValidFrameCount: frames_per_quantum,
            u32BufferFlags: BUFFER_VALID,
            u32Signature: 0x4150_4F50,
        };
        let inplace_in_ptr: *const APO_CONNECTION_PROPERTY = &inplace_prop;
        let mut inplace_out_ptr: *mut APO_CONNECTION_PROPERTY = &mut inplace_prop;

        let mut inplace_matched = false;
        for _ in 0..6 {
            fill_sine(&mut in_buf, &mut phase);
            let expected = in_buf.iter().copied().fold(0.0f32, f32::max) * 0.25;
            apo_rt.APOProcess(1, &inplace_in_ptr, 1, &mut inplace_out_ptr);
            thread::sleep(Duration::from_millis(10));
            let actual = in_buf.iter().copied().fold(0.0f32, f32::max);
            if (actual - expected).abs() < 0.02 {
                inplace_matched = true;
            }
        }
        assert!(inplace_matched, "Ошибка: режим In-Place не обработал буфер корректно!");
        println!("      OK: In-Place буфер обработан без ошибок и алиасинга.");

        // --- ТЕСТ 4: Watchdog ---
        println!("[6/6] Тест 4: Проверка Watchdog (автоматический откат на оригинал)...");
        worker_alive.store(false, Ordering::Release);
        for _ in 0..10 {
            fill_sine(&mut in_buf, &mut phase);
            apo_rt.APOProcess(1, &in_prop_ptr, 1, &mut out_prop_ptr);
        }
        assert_eq!(
            in_buf, out_buf,
            "Ошибка: APO не вернулся в Passthrough после остановки heartbeat!"
        );
        println!("      OK: При остановке движка микрофон плавно вернулся на оригинал.");

        worker_running.store(false, Ordering::Release);
        let _ = worker.join();

        apo_cfg.UnlockForProcess()?;
        ManuallyDrop::drop(&mut std::ptr::read(&in_desc.pFormat));
        ManuallyDrop::drop(&mut std::ptr::read(&out_desc.pFormat));
        drop(apo_rt);
        drop(apo_cfg);
        drop(apo);

        assert_eq!(
            dll_can_unload_now(),
            S_OK,
            "Ошибка: остались неосвобождённые COM-ссылки в DLL!"
        );
        FreeLibrary(hmodule)?;
        CoUninitialize();
    }

    println!("\nВсе автономные тесты Этапа 2.1 пройдены успешно.");
    Ok(())
}

fn main() -> Result<()> {
    if std::env::args().any(|a| a == "--live") {
        run_live_mode()
    } else {
        run_offline_tests()
    }
}
