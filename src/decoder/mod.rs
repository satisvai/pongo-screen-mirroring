#[cfg(windows)]
mod mf;
#[cfg(windows)]
pub use mf::H264Decoder;

#[cfg(target_os = "linux")]
mod ffmpeg_linux;
#[cfg(target_os = "linux")]
pub use ffmpeg_linux::H264Decoder;
