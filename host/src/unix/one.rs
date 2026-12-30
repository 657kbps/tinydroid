//! Process ancestry check for --program on Unix (no machine-wide single-instance lock).
use std::os::unix::fs::MetadataExt;

/// Has the device started this process with this same program?
pub fn child() -> bool {
    let file = |p: &str| std::fs::metadata(format!("/proc/{p}/exe")).map(|m| (m.dev(), m.ino())).ok();
    let parent = |p: i32| std::fs::read_to_string(format!("/proc/{p}/stat")).ok()?.rsplit_once(") ")?.1.split(' ').nth(1)?.parse::<i32>().ok();
    let Some(me) = file("self") else { return false };
    let mut p = std::os::unix::process::parent_id() as i32;
    for _ in 0..64 {
        if p <= 1 { return false; }
        if file(&p.to_string()) == Some(me) { return true; }
        p = match parent(p) { Some(next) if next != p => next, _ => return false };
    }
    false
}
