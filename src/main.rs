#![forbid(unsafe_code)]

#[cfg(windows)]
#[global_allocator]
static ALLOCATOR: mimalloc::MiMalloc = mimalloc::MiMalloc;

fn main() -> std::process::ExitCode {
    std::process::ExitCode::from(u8::try_from(tift::run_cli()).unwrap_or(2))
}
