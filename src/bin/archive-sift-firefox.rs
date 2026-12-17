use std::path::Path;

use archive_sift::services::firefox_torrents;
use archive_sift::AppResult;

fn main() -> AppResult<()> {
    let mut args = std::env::args_os().skip(1);
    let manifest = args
        .next()
        .ok_or("Firefox native host requires its manifest path.")?;
    let caller = args
        .next()
        .ok_or("Firefox native host requires the extension ID.")?;
    let caller = caller.to_str().ok_or("Invalid Firefox extension ID.")?;
    firefox_torrents::run_native(Path::new(&manifest), caller)
}
