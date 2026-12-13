//! Opt-in local measurement. Never use this wall-clock mapping for control.
//! Only comparable when both endpoints and proxies run on the same host.
use anyhow::Result;
use std::{
    fs::File,
    io::Write,
    time::{Instant, SystemTime},
};

pub fn trace(start: Instant, header: &str) -> Result<Option<File>> {
    let Some(path) = std::env::var_os("RD_LAB_TRACE") else {
        return Ok(None);
    };
    let origin = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH)? - start.elapsed();
    let mut file = File::create_new(path)?;
    writeln!(file, "# origin_us={}\n{header}", origin.as_micros())?;
    Ok(Some(file))
}
