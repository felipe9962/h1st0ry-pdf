//! Keeps the compressed data of a huge image from piling up in memory as it is read.

/// Tells the system that a stretch of a mapped file has been read and will not be needed soon. It has to
/// stay readable all the same, so this only touches pages known to come from a file and never written:
/// they come back from it when read again. Does nothing about other memory, or on other systems.
pub struct Reader {
    /// Addresses of the mapped file, if that is where the data are.
    #[cfg(target_os = "linux")]
    mapped: std::ops::Range<usize>,
}

/// A multiple of every page size in use.
#[cfg(target_os = "linux")]
const PAGE: usize = 1 << 16;

#[cfg(target_os = "linux")]
impl Reader {
    pub fn new(data: &[u8]) -> Reader {
        let at = data.as_ptr() as usize;
        let maps = std::fs::read_to_string("/proc/self/maps").unwrap_or_default();
        // "from-to perms offset device inode path"
        let found = maps.lines().find_map(|l| {
            let mut f = l.split_ascii_whitespace();
            let (from, to) = f.next()?.split_once('-')?;
            let r = usize::from_str_radix(from, 16).ok()?..usize::from_str_radix(to, 16).ok()?;
            let file = f.next()? == "r--p" && f.nth(2)? != "0" && f.next()?.starts_with('/');
            (r.contains(&at) && file).then_some(r)
        });
        Reader { mapped: found.unwrap_or(0..0) }
    }

    pub fn done_with(&self, data: &[u8]) {
        unsafe extern "C" {
            fn madvise(addr: *mut u8, len: usize, advice: i32) -> i32;
        }
        const MADV_DONTNEED: i32 = 4;
        let at = data.as_ptr() as usize;
        // Down to a page border on both sides: what is left over goes with the next stretch.
        let from = (at / PAGE * PAGE).max(self.mapped.start);
        let to = ((at + data.len()) / PAGE * PAGE).min(self.mapped.end);
        if from < to {
            // SAFETY: the pages belong to a private, read-only mapping of a file, checked in `new`, which
            // `data` keeps in place. Dropping them changes nothing that a program can see: they are read
            // from the file again.
            unsafe { madvise(from as *mut u8, to - from, MADV_DONTNEED) };
        }
    }
}

#[cfg(not(target_os = "linux"))]
impl Reader {
    pub fn new(_: &[u8]) -> Reader {
        Reader {}
    }
    pub fn done_with(&self, _: &[u8]) {}
}
