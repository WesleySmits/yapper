//! Microphone permission (TCC), through `AVCaptureDevice`.

use block2::RcBlock;
use objc2::runtime::Bool;
use objc2::{class, msg_send};
use objc2_foundation::NSString;
use std::sync::mpsc::{Receiver, channel};

#[link(name = "AVFoundation", kind = "framework")]
unsafe extern "C" {
    static AVMediaTypeAudio: &'static NSString;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Permission {
    Granted,
    Denied,
    Undetermined,
}

pub fn status() -> Permission {
    // SAFETY: documented class method returning an NSInteger enum.
    let status: isize = unsafe {
        msg_send![class!(AVCaptureDevice), authorizationStatusForMediaType: AVMediaTypeAudio]
    };
    match status {
        3 => Permission::Granted,
        0 => Permission::Undetermined,
        _ => Permission::Denied,
    }
}

/// Shows the system prompt. The answer arrives on the returned channel.
pub fn request() -> Receiver<bool> {
    let (tx, rx) = channel();
    let block = RcBlock::new(move |granted: Bool| {
        let _ = tx.send(granted.as_bool());
    });
    // SAFETY: documented class method; the framework copies the block.
    unsafe {
        let _: () = msg_send![
            class!(AVCaptureDevice),
            requestAccessForMediaType: AVMediaTypeAudio,
            completionHandler: &*block
        ];
    }
    rx
}
