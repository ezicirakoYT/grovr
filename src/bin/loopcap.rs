//! Testing: records what one process plays (WASAPI process loopback, so other apps' sound stays out) to raw f32.
//! usage: loopcap <out.f32> <seconds> <pid>   — prints "48000 2 32" (the format it records in)
use std::sync::mpsc::{channel, Sender};
use std::sync::Mutex;
use windows::core::{implement, IUnknown, Interface, HRESULT, PROPVARIANT};
use windows::Win32::Media::Audio::*;
use windows::Win32::System::Com::*;

#[implement(IActivateAudioInterfaceCompletionHandler, IAgileObject)]
struct Done(Mutex<Sender<Option<IAudioClient>>>);
impl IActivateAudioInterfaceCompletionHandler_Impl for Done_Impl {
    fn ActivateCompleted(&self, op: Option<&IActivateAudioInterfaceAsyncOperation>) -> windows::core::Result<()> {
        let mut hr = HRESULT(0);
        let mut unk: Option<IUnknown> = None;
        let c = unsafe { op.and_then(|op| op.GetActivateResult(&mut hr, &mut unk).ok()) }.and_then(|_| if hr.is_ok() { unk.and_then(|u| u.cast::<IAudioClient>().ok()) } else { None });
        let _ = self.0.lock().unwrap().send(c);
        Ok(())
    }
}
impl IAgileObject_Impl for Done_Impl {}

#[repr(C)]
struct Blob { vt: u16, r: [u16; 3], cb: u32, pad: u32, data: *const u8 }

fn main() -> windows::core::Result<()> {
    let a: Vec<String> = std::env::args().collect();
    let out = a.get(1).cloned().unwrap_or("cap.f32".into());
    let secs = a.get(2).and_then(|s| s.parse::<f64>().ok()).unwrap_or(5.0);
    let pid: u32 = a.get(3).and_then(|s| s.parse().ok()).expect("pid");
    unsafe {
        CoInitializeEx(None, COINIT_MULTITHREADED).ok()?;
        let params = AUDIOCLIENT_ACTIVATION_PARAMS {
            ActivationType: AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK,
            Anonymous: AUDIOCLIENT_ACTIVATION_PARAMS_0 { ProcessLoopbackParams: AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS { TargetProcessId: pid, ProcessLoopbackMode: PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE } },
        };
        let blob = Blob { vt: 65, r: [0; 3], cb: std::mem::size_of_val(&params) as u32, pad: 0, data: &params as *const _ as *const u8 };
        let (tx, rx) = channel();
        let h: IActivateAudioInterfaceCompletionHandler = Done(Mutex::new(tx)).into();
        let _op = ActivateAudioInterfaceAsync(VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK, &IAudioClient::IID, Some(&blob as *const Blob as *const PROPVARIANT), &h)?;
        let client = rx.recv().unwrap().expect("activation failed");
        let (rate, ch) = (48000u32, 2usize);
        let w = WAVEFORMATEX { wFormatTag: 3, nChannels: ch as u16, nSamplesPerSec: rate, nAvgBytesPerSec: rate * 8, nBlockAlign: 8, wBitsPerSample: 32, cbSize: 0 };
        client.Initialize(AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_LOOPBACK | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM, 2_000_000, 0, &w, None)?;
        let cap: IAudioCaptureClient = client.GetService()?;
        client.Start()?;
        println!("{rate} {ch} 32");
        let mut data: Vec<u8> = Vec::new();
        let t = std::time::Instant::now();
        let mut silent = 0u64;
        while t.elapsed().as_secs_f64() < secs {
            std::thread::sleep(std::time::Duration::from_millis(5));
            loop {
                if cap.GetNextPacketSize()? == 0 { break; }
                let (mut p, mut frames, mut flags) = (std::ptr::null_mut(), 0u32, 0u32);
                cap.GetBuffer(&mut p, &mut frames, &mut flags, None, None)?;
                let bytes = frames as usize * ch * 4;
                if flags & (AUDCLNT_BUFFERFLAGS_SILENT.0 as u32) != 0 { data.extend(std::iter::repeat(0u8).take(bytes)); silent += frames as u64; } else { data.extend_from_slice(std::slice::from_raw_parts(p, bytes)); }
                cap.ReleaseBuffer(frames)?;
            }
        }
        let _ = client.Stop();
        std::fs::write(&out, &data).unwrap();
        eprintln!("{} frames ({} flagged silent)", data.len() / (ch * 4), silent);
    }
    Ok(())
}
