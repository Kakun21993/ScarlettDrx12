//! Whether Windows has an audio output for the title to play through.
//!
//! The title asks Windows for the default playback device
//! (`IMMDeviceEnumerator::GetDefaultAudioEndpoint(eRender, eConsole)`). With
//! none (every playback device unplugged, disabled or missing) it gets
//! `E_NOTFOUND`, and the title's own audio code then keeps a lock it never
//! lets go: the story's loading screen waits forever, and on the first screen
//! the title stops on its own check after about 15 seconds (issue #305). Any
//! playback device, even a virtual one, avoids that particular failure, and
//! so does the audio lock fix (`apps/darner` `audio_lock.rs`, on unless
//! `DARNER_AUDIO_LOCK_FIX=0`), with which the title runs on without sound.
//! An endpoint can also exist while Windows cannot create the title's
//! spatial audio stream (#256). The start checks both before the title runs.

use std::mem::{ManuallyDrop, size_of_val};
use std::ptr::NonNull;
use windows::Win32::Foundation::{E_POINTER, HANDLE, REGDB_E_CLASSNOTREG};
use windows::Win32::Media::Audio::{
    AudioCategory_GameEffects, AudioObjectType_FrontLeft, AudioObjectType_FrontRight, IMMDevice,
    IMMDeviceEnumerator, ISpatialAudioClient, ISpatialAudioObjectRenderStream, MMDeviceEnumerator,
    SpatialAudioObjectRenderStreamActivationParams, WAVEFORMATEX, eConsole, eRender,
};
use windows::Win32::System::Com::{
    BLOB, CLSCTX_ALL, CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoUninitialize,
    StructuredStorage::PROPVARIANT,
};
use windows::Win32::System::{Threading::CreateEventW, Variant::VT_BLOB};
use windows::core::{HRESULT, Owned};

/// `HRESULT_FROM_WIN32(ERROR_NOT_FOUND)`: no device for that role.
const E_NOTFOUND: HRESULT = HRESULT(0x8007_0490_u32 as i32);

/// What the start says when there is no playback device and the title's
/// audio lock is left as it is (`DARNER_AUDIO_LOCK_FIX=0`): a few lines of at
/// most 52 characters, in what the picture's font draws.
pub const NO_OUTPUT_NOTICE: [&str; 3] = [
    "NO AUDIO OUTPUT: THE GAME FREEZES WHEN LOADING",
    "TURN ON A PLAYBACK DEVICE (EVEN A VIRTUAL ONE)",
    "IN WINDOWS SOUND SETTINGS, THEN START AGAIN",
];

/// As [`NO_OUTPUT_NOTICE`], with the audio lock fix on (the default,
/// `apps/darner` `audio_lock.rs`): the title's mix gives its lock back
/// without an output, so the title runs on without sound.
pub const NO_OUTPUT_NOTICE_FIXED: [&str; 3] = [
    "NO AUDIO OUTPUT: THE GAME RUNS WITHOUT SOUND",
    "TURN ON A PLAYBACK DEVICE (EVEN A VIRTUAL ONE)",
    "IN WINDOWS SOUND SETTINGS, THEN START AGAIN",
];

/// The notice for a missing playback device, by `DARNER_AUDIO_LOCK_FIX`
/// (on unless it is `0`, as `apps/darner` `audio_lock.rs` reads it).
pub fn no_output_notice() -> [&'static str; 3] {
    if std::env::var("DARNER_AUDIO_LOCK_FIX").is_ok_and(|v| v.trim() == "0") {
        NO_OUTPUT_NOTICE
    } else {
        NO_OUTPUT_NOTICE_FIXED
    }
}

/// `Some(true)` if Windows has a default playback device, `Some(false)` if
/// it has none, `None` if it could not be asked.
///
/// Asked on a thread of its own, so that the calling thread's COM apartment
/// is left for the title to choose.
pub fn has_playback_device() -> Option<bool> {
    ask(|_| Ok(())).map(|output| matches!(output, Output::Present(_)))
}

type SpatialResult<T = ()> = Result<T, (&'static str, HRESULT)>;

const CLIENT: &str = "SPATIAL AUDIO CLIENT ACTIVATION";
const FORMATS: &str = "SPATIAL AUDIO FORMAT ENUMERATION";
const FORMAT: &str = "SPATIAL AUDIO FORMAT 0";
const EVENT: &str = "SPATIAL AUDIO EVENT CREATION";
const STREAM: &str = "SPATIAL AUDIO STREAM ACTIVATION";

enum Output {
    Missing,
    Present(SpatialResult),
}

/// The startup check also asks for a stream, releasing it without playing anything.
pub fn startup_notice() -> Vec<String> {
    notice(ask(spatial_stream))
}

fn notice(output: Option<Output>) -> Vec<String> {
    match output {
        Some(Output::Missing) => no_output_notice().map(String::from).into(),
        Some(Output::Present(Err((stage, hr)))) => {
            tracing::warn!(stage, hresult = format_args!("{:#010x}", hr.0 as u32),
                "Windows spatial audio preflight failed on the default playback device");
            let mut lines = vec![format!("{stage} FAILED: 0X{:08X}", hr.0 as u32)];
            let advice = if stage == EVENT {
                ["DARNER COULD NOT COMPLETE THE AUDIO CHECK",
                 "RESTART DARNER TO RETRY THE CHECK"]
            } else if hr == REGDB_E_CLASSNOTREG {
                ["WINDOWS SPATIAL AUDIO CLASS IS NOT REGISTERED",
                 "REPAIR WINDOWS SYSTEM FILES, THEN RESTART DARNER"]
            } else {
                ["CHECK YOUR OUTPUT DEVICE IN WINDOWS SOUND SETTINGS",
                 "CHECK ITS AUDIO DRIVER, THEN RESTART DARNER"]
            };
            lines.extend(advice.map(String::from));
            lines
        }
        Some(Output::Present(Ok(()))) | None => Vec::new(),
    }
}

fn ask(probe: fn(&IMMDevice) -> SpatialResult) -> Option<Output> {
    std::thread::Builder::new()
        .name("darner audio output check".into())
        .spawn(move || {
            // SAFETY: this worker owns the apartment. The endpoint, enumerator
            // and any stream opened by the probe are released before uninitializing.
            unsafe {
                CoInitializeEx(None, COINIT_MULTITHREADED).ok().ok()?;
                let answer = CoCreateInstance::<_, IMMDeviceEnumerator>(&MMDeviceEnumerator, None, CLSCTX_ALL)
                    .ok()
                    .and_then(|devices| check_endpoint(devices.GetDefaultAudioEndpoint(eRender, eConsole), probe));
                CoUninitialize();
                answer
            }
        })
        .ok()?.join().ok().flatten()
}

fn check_endpoint<T>(endpoint: windows::core::Result<T>, probe: impl FnOnce(&T) -> SpatialResult) -> Option<Output> {
    match endpoint {
        Ok(device) => Some(Output::Present(probe(&device))),
        Err(e) if e.code() == E_NOTFOUND => Some(Output::Missing),
        Err(_) => None,
    }
}

fn preferred_format(format: windows::core::Result<*mut WAVEFORMATEX>) -> SpatialResult<NonNull<WAVEFORMATEX>> {
    let ptr = format.map_err(|e| (FORMAT, e.code()))?;
    NonNull::new(ptr).ok_or((FORMAT, E_POINTER))
}

fn stream_params(format: NonNull<WAVEFORMATEX>, event: HANDLE) -> SpatialAudioObjectRenderStreamActivationParams {
    SpatialAudioObjectRenderStreamActivationParams {
        ObjectFormat: format.as_ptr(),
        StaticObjectTypeMask: AudioObjectType_FrontLeft | AudioObjectType_FrontRight,
        MinDynamicObjectCount: 0, MaxDynamicObjectCount: 0,
        Category: AudioCategory_GameEffects, EventHandle: event,
        NotifyObject: ManuallyDrop::new(None),
    }
}

fn spatial_stream(device: &IMMDevice) -> SpatialResult {
    // SAFETY: a live default endpoint in this worker's COM apartment.
    let client: ISpatialAudioClient = unsafe { device.Activate(CLSCTX_INPROC_SERVER, None) }
        .map_err(|e| (CLIENT, e.code()))?;
    // SAFETY: the client and its enumerator stay live until after stream release.
    let formats = unsafe { client.GetSupportedAudioObjectFormatEnumerator() }
        .map_err(|e| (FORMATS, e.code()))?;
    // SAFETY: index 0 is the preferred object format. As in Microsoft's spatial
    // audio sample, borrow the entire descriptor, including any extension.
    let format = preferred_format(unsafe { formats.GetFormat(0) })?;
    // SAFETY: the new, unnamed auto-reset event belongs to this scope.
    let event = unsafe { Owned::new(CreateEventW(None, false, false, None)
        .map_err(|e| (EVENT, e.code()))?) };
    let params = stream_params(format, *event);
    // ActivateSpatialAudioStream takes a borrowed VT_BLOB. PROPVARIANT's
    // destructor would try to free the stack-backed params via PropVariantClear.
    let mut variant = ManuallyDrop::new(PROPVARIANT::default());
    // SAFETY: the zero-initialized variant is being set to its VT_BLOB arm.
    let value = unsafe { &mut *variant.Anonymous.Anonymous };
    value.vt = VT_BLOB;
    value.Anonymous.blob = BLOB {
        cbSize: size_of_val(&params) as u32,
        pBlobData: (&raw const params).cast_mut().cast(),
    };
    // SAFETY: params, format and event remain live through the call and the
    // immediate release of the stream. No audio objects are started.
    unsafe { client.ActivateSpatialAudioStream::<ISpatialAudioObjectRenderStream>(&*variant) }
        .map(drop)
        .map_err(|e| (STREAM, e.code()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stream_uses_the_complete_preferred_format_and_static_stereo() {
        use windows::Win32::Media::Audio::{WAVEFORMATEXTENSIBLE, WAVEFORMATEXTENSIBLE_0};
        let mut format = WAVEFORMATEXTENSIBLE {
            Format: WAVEFORMATEX {
                wFormatTag: 0xfffe, nChannels: 1, nSamplesPerSec: 48_000,
                nAvgBytesPerSec: 192_000, nBlockAlign: 4, wBitsPerSample: 32, cbSize: 22,
            },
            Samples: WAVEFORMATEXTENSIBLE_0 { wValidBitsPerSample: 32 },
            dwChannelMask: 4, // front centre, a mono object
            SubFormat: windows::core::GUID::from_u128(0x00000003_0000_0010_8000_00aa00389b71), // IEEE float
        };
        let ptr = (&raw mut format).cast::<WAVEFORMATEX>();
        let event = HANDLE(std::ptr::dangling_mut());
        let params = stream_params(preferred_format(Ok(ptr)).unwrap(), event);
        // Copy packed fields before borrowing them in assertions.
        let (object_format, mask, min, max, category, handle) = (
            params.ObjectFormat, params.StaticObjectTypeMask.0, params.MinDynamicObjectCount,
            params.MaxDynamicObjectCount, params.Category.0, params.EventHandle,
        );
        assert_eq!(object_format, ptr.cast_const());
        assert_eq!((mask, min, max, category, handle), (0x6, 0, 0, 6, event));
    }

    #[test]
    fn format_zero_reports_null_or_the_original_hresult() {
        use windows::core::Error;
        let other = HRESULT(0x8007_0057u32 as i32);
        assert_eq!(preferred_format(Ok(std::ptr::null_mut())), Err((FORMAT, E_POINTER)));
        assert_eq!(preferred_format(Err(Error::from_hresult(other))), Err((FORMAT, other)));
    }

    #[test]
    fn present_endpoint_can_fail_to_activate_a_spatial_stream() {
        let lines = notice(check_endpoint(Ok(()), |_| Err((STREAM, REGDB_E_CLASSNOTREG))));
        assert_eq!(lines[0], "SPATIAL AUDIO STREAM ACTIVATION FAILED: 0X80040154");
        assert!(lines[1].contains("NOT REGISTERED"));
        let lines = notice(check_endpoint(Ok(()), |_| Err((STREAM, HRESULT(0x8889_0004u32 as i32)))));
        assert_eq!(lines[0], "SPATIAL AUDIO STREAM ACTIVATION FAILED: 0X88890004");
        assert!(lines[1].contains("SOUND SETTINGS"));
    }

    #[test]
    fn local_event_failure_only_advises_retrying_the_check() {
        for hr in [HRESULT(0x8007_0008u32 as i32), REGDB_E_CLASSNOTREG] {
            let lines = notice(check_endpoint(Ok(()), |_| Err((EVENT, hr))));
            assert_eq!(lines[0], format!("SPATIAL AUDIO EVENT CREATION FAILED: 0X{:08X}", hr.0 as u32));
            assert_eq!(lines[1..], [
                "DARNER COULD NOT COMPLETE THE AUDIO CHECK", "RESTART DARNER TO RETRY THE CHECK",
            ]);
        }
    }

    #[test]
    fn missing_healthy_and_unavailable_keep_their_existing_notices() {
        use windows::core::Error;
        let absent = |hr| check_endpoint(Err::<(), _>(Error::from_hresult(hr)), |_| panic!("no endpoint to probe"));
        assert_eq!(notice(absent(E_NOTFOUND)), no_output_notice());
        assert!(notice(absent(REGDB_E_CLASSNOTREG)).is_empty());
        assert!(notice(check_endpoint(Ok(()), |_| Ok(()))).is_empty());
        assert!(notice(None).is_empty());
    }

    #[test]
    fn notice_fits_the_picture() {
        let mut lines = notice(Some(Output::Missing));
        lines.extend(NO_OUTPUT_NOTICE.into_iter().chain(NO_OUTPUT_NOTICE_FIXED).map(String::from));
        for stage in [CLIENT, FORMATS, FORMAT, EVENT, STREAM] {
            for code in [REGDB_E_CLASSNOTREG, HRESULT(-1)] {
                lines.extend(notice(Some(Output::Present(Err((stage, code))))));
            }
        }
        for line in lines {
            assert!(line.len() <= 52, "{line}");
            assert!(
                line.chars().all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || " .,:()/-+".contains(c)),
                "{line}"
            );
        }
    }

    #[test]
    fn asking_does_not_fail() {
        // Whatever this machine has, the question gets an answer or none, without a panic.
        let endpoint = has_playback_device();
        match ask(spatial_stream) {
            Some(Output::Present(result)) => eprintln!("default playback: {endpoint:?}, spatial stream: {result:?}"),
            Some(Output::Missing) => eprintln!("default playback: {endpoint:?}, missing endpoint"),
            None => eprintln!("default playback: {endpoint:?}, endpoint query unavailable"),
        }
    }
}
