//! Tests of the pure parts of `win_foreground`: path decoding, PEB parsing over fake memory,
//! and the choice of the foreground process.

use super::*;

fn w(s: &str) -> Vec<u16> {
    s.encode_utf16().collect()
}

#[test]
fn dos_paths_are_normalised() {
    assert_eq!(
        dos_path(&w(r"C:\Users\x\")),
        Some(PathBuf::from(r"C:\Users\x"))
    );
    assert_eq!(dos_path(&w(r"C:\")), Some(PathBuf::from(r"C:\")));
    assert_eq!(dos_path(&w(r"D:\a b\c")), Some(PathBuf::from(r"D:\a b\c")));
    assert_eq!(
        dos_path(&w(r"\\srv\share\d\")),
        Some(PathBuf::from(r"\\srv\share\d"))
    );
    assert_eq!(
        dos_path(&w(r"\\?\C:\long\")),
        Some(PathBuf::from(r"C:\long"))
    );
}

#[test]
fn paths_that_are_not_plain_directories_are_refused() {
    for bad in [
        "",
        r"rel\path",
        "C:rel",
        r"\\?\UNC\srv\share",
        r"\\.\pipe\x",
        r"\\?\Volume{1}\",
        "C:\\a\u{0}b",
        "\\",
        r"\\\x",
    ] {
        assert_eq!(dos_path(&w(bad)), None, "{bad:?}");
    }
}

/// Fake target memory: a flat byte array at a base address.
struct Mem {
    base: u64,
    bytes: Vec<u8>,
}

impl Mem {
    fn new(size: usize) -> Mem {
        Mem {
            base: 0x1000,
            bytes: vec![0; size],
        }
    }
    fn put(&mut self, at: u64, data: &[u8]) {
        let o = (at - self.base) as usize;
        self.bytes[o..o + data.len()].copy_from_slice(data);
    }
    fn reader(&self) -> impl FnMut(u64, &mut [u8]) -> bool + '_ {
        move |at, buf| {
            let Some(o) = at.checked_sub(self.base) else {
                return false;
            };
            let o = o as usize;
            match self.bytes.get(o..o.saturating_add(buf.len())) {
                Some(s) if s.len() == buf.len() => {
                    buf.copy_from_slice(s);
                    true
                }
                _ => false,
            }
        }
    }
}

fn utf16le(s: &str) -> Vec<u8> {
    s.encode_utf16().flat_map(u16::to_le_bytes).collect()
}

fn layout64(m: &mut Mem, len: u16, max: u16, text: &[u8]) {
    m.put(0x1000 + 0x20, &0x1100u64.to_le_bytes()); // PEB.ProcessParameters
    m.put(0x1100 + 0x38, &len.to_le_bytes());
    m.put(0x1100 + 0x3a, &max.to_le_bytes());
    m.put(0x1100 + 0x40, &0x1300u64.to_le_bytes());
    m.put(0x1300, text);
}

fn layout32(m: &mut Mem, len: u16, max: u16, text: &[u8]) {
    m.put(0x1000 + 0x10, &0x1100u32.to_le_bytes());
    m.put(0x1100 + 0x24, &len.to_le_bytes());
    m.put(0x1100 + 0x26, &max.to_le_bytes());
    m.put(0x1100 + 0x28, &0x1300u32.to_le_bytes());
    m.put(0x1300, text);
}

#[test]
fn the_64_bit_layout_is_read() {
    let t = utf16le(r"C:\Temp\proj\");
    let mut m = Mem::new(0x2000);
    layout64(&mut m, t.len() as u16, t.len() as u16 + 2, &t);
    assert_eq!(
        current_directory(Peb::Native(0x1000), &mut m.reader()),
        Some(PathBuf::from(r"C:\Temp\proj"))
    );
}

#[test]
fn the_32_bit_layout_is_read() {
    let t = utf16le(r"C:\Temp\x86");
    let mut m = Mem::new(0x2000);
    layout32(&mut m, t.len() as u16, t.len() as u16 + 2, &t);
    assert_eq!(
        current_directory(Peb::Wow32(0x1000), &mut m.reader()),
        Some(PathBuf::from(r"C:\Temp\x86"))
    );
    // The same memory read as a 64-bit PEB is nonsense, not a directory.
    assert_eq!(
        current_directory(Peb::Native(0x1000), &mut m.reader()),
        None
    );
}

#[test]
fn garbage_gives_none() {
    let t = utf16le(r"C:\ok");
    let n = t.len() as u16;
    // Length above MaximumLength, odd length, zero length, over the cap.
    for (len, max) in [(n + 2, n), (n - 1, n + 2), (0, 8), (65_535, 65_535)] {
        let mut m = Mem::new(0x2000);
        layout64(&mut m, len, max, &t);
        assert_eq!(
            current_directory(Peb::Native(0x1000), &mut m.reader()),
            None
        );
    }
    // A string that is not a path.
    let t = utf16le("not absolute");
    let mut m = Mem::new(0x2000);
    layout64(&mut m, t.len() as u16, t.len() as u16, &t);
    assert_eq!(
        current_directory(Peb::Native(0x1000), &mut m.reader()),
        None
    );
    // Unreadable memory at every step, null pointers, addresses that overflow.
    let m = Mem::new(0x40);
    assert_eq!(
        current_directory(Peb::Native(0x1000), &mut m.reader()),
        None
    );
    assert_eq!(
        current_directory(Peb::Native(u64::MAX - 4), &mut m.reader()),
        None
    );
    assert_eq!(
        current_directory(Peb::Wow32(u64::MAX), &mut m.reader()),
        None
    );
    let mut m = Mem::new(0x2000);
    layout64(&mut m, 4, 4, &utf16le("C:"));
    m.put(0x1000 + 0x20, &0u64.to_le_bytes());
    assert_eq!(
        current_directory(Peb::Native(0x1000), &mut m.reader()),
        None
    );
    // A buffer pointer past the readable memory.
    let mut m = Mem::new(0x2000);
    layout64(&mut m, 8, 8, &utf16le(r"C:\a"));
    m.put(0x1100 + 0x40, &0xdead_0000u64.to_le_bytes());
    assert_eq!(
        current_directory(Peb::Native(0x1000), &mut m.reader()),
        None
    );
}

fn n(pid: u32, created: u64) -> Node {
    Node { pid, created }
}

#[test]
fn descendants_follow_parents_and_ignore_reused_pids() {
    let shell = n(10, 100);
    // 11 child of shell; 12 child of 11; 13 claims parent 10 but is older (pid reuse); 14 is
    // below 13 so is left out; 15 belongs to someone else; 16 cannot be asked about.
    let edges = [
        (11, 10),
        (12, 11),
        (13, 10),
        (14, 13),
        (15, 99),
        (16, 10),
        (17, 16),
    ];
    let created = |pid| match pid {
        11 => Some(150),
        12 => Some(200),
        13 => Some(50),
        14 => Some(300),
        15 => Some(400),
        _ => None,
    };
    let got = descendants(shell, &edges, &mut |p| created(p));
    assert_eq!(got, vec![n(11, 150), n(12, 200)]);
}

#[test]
fn descendants_survive_cycles_and_floods() {
    // A cycle through the root and itself.
    let edges = [(1, 1), (2, 1), (1, 2), (3, 2), (2, 3)];
    let got = descendants(n(1, 0), &edges, &mut |_| Some(5));
    assert_eq!(got.len(), 2);
    // More than the bound.
    let edges: Vec<(u32, u32)> = (2..2000).map(|p| (p, 1)).collect();
    let got = descendants(n(1, 0), &edges, &mut |_| Some(5));
    assert_eq!(got.len(), MAX_DESCENDANTS);
}

#[test]
fn the_newest_eligible_descendant_is_the_foreground() {
    let shell = n(10, 100);
    let nodes = [n(11, 150), n(12, 300), n(13, 200)];
    assert_eq!(pick(shell, &nodes, &mut |_| true), n(12, 300));
    // The newest is not attached to the console (a GUI program): the next one is.
    assert_eq!(pick(shell, &nodes, &mut |p| p != 12), n(13, 200));
    assert_eq!(pick(shell, &nodes, &mut |_| false), shell);
    assert_eq!(pick(shell, &[], &mut |_| true), shell);
    // Equal times: the later one (deeper in the tree) wins.
    assert_eq!(
        pick(shell, &[n(1, 5 + 100), n(2, 105)], &mut |_| true),
        n(2, 105)
    );
}

#[test]
fn this_process_has_a_directory_and_a_missing_one_has_none() {
    let got = directory_of(std::process::id()).expect("own directory");
    let want = std::env::current_dir().unwrap();
    assert_eq!(
        got.to_string_lossy().to_lowercase(),
        dos_path(&w(&want.to_string_lossy()))
            .unwrap()
            .to_string_lossy()
            .to_lowercase()
    );
    assert_eq!(directory_of(u32::MAX - 1), None);
    assert_eq!(directory_of(0), None);
    assert_eq!(foreground_group(u32::MAX - 1), None);
    assert!(foreground(u32::MAX - 1).is_none());
}

#[test]
fn powershell_images_are_recognised_by_file_name() {
    for p in [
        r"C:\Windows\System32\WindowsPowerShell\v1.0\powershell.exe",
        r"C:\Program Files\PowerShell\7\pwsh.exe",
        r"c:\x\PWSH.EXE",
        "PowerShell.exe",
        "/usr/bin/pwsh.exe",
    ] {
        assert!(is_powershell_image(&file_name_lower(p)), "{p}");
    }
    for p in [
        r"C:\Windows\System32\cmd.exe",
        r"C:\x\powershell.exe.bak",
        r"C:\x\mypwsh.exe",
        r"C:\x\pwsh",
        "",
        r"C:\powershell.exe\cmd.exe",
    ] {
        assert!(!is_powershell_image(&file_name_lower(p)), "{p}");
    }
}
