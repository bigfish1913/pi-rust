//! 实机探针：真实会话根列举（`MIRACH_DEBUG_LIST` + `--ignored`）。

use super::*;

#[test]
#[ignore]
fn debug_list_real_root() {
    let Ok(root) = std::env::var("MIRACH_DEBUG_LIST") else {
        return;
    };
    let started = std::time::Instant::now();
    let files = list_session_files_sync(std::path::Path::new(&root));
    println!("FILES {} in {:?}", files.len(), started.elapsed());
}
