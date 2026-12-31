//! Native COM DLL. The Windows Camera Frame Server loads this library in its
//! own MTA. No desktop UI, decoder, or Tokio runtime is linked into the DLL.
#![cfg(target_os = "windows")]

mod activation;
mod frame;
#[path = "../handle.rs"]
mod handle;
mod host;
mod source;

use frame::SOURCE_ID;
use handle::OwnedHandle;
