//! The memory allocator this build of Proxy uses.
//!
//! Default builds use the system allocator, which is glibc `malloc` on the
//! Linux release targets. The allocator trial adds Cargo features that swap
//! the Rust global allocator on Linux:
//!
//! - `jemalloc`: jemalloc with prefixed symbols. Rust allocations go to
//!   jemalloc, and C libraries that call `malloc` directly (`aws-lc-sys`,
//!   `openssl-sys`) keep using glibc, so the process runs two heaps.
//! - `jemalloc-unprefixed`: jemalloc that also replaces C `malloc`, with
//!   background purging threads on.
//! - `mimalloc`: mimalloc as the Rust global allocator.
//!
//! If more than one is enabled, as `cargo clippy --all-features` does,
//! `jemalloc-unprefixed` wins over `jemalloc`, which wins over `mimalloc`.
//! The startup log names the allocator the binary actually uses.

#[cfg(all(target_os = "linux", feature = "jemalloc"))]
#[global_allocator]
static GLOBAL: tikv_jemallocator::Jemalloc = tikv_jemallocator::Jemalloc;

#[cfg(all(target_os = "linux", feature = "mimalloc", not(feature = "jemalloc")))]
#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

// With both features on, as under `--all-features`, jemalloc wins and mimalloc
// is linked but unused.
#[cfg(all(target_os = "linux", feature = "mimalloc", feature = "jemalloc"))]
use mimalloc as _;

/// An allocator Proxy can be built with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Allocator {
    /// The platform allocator: glibc `malloc` on Linux.
    System,
    /// jemalloc for Rust allocations only.
    Jemalloc,
    /// jemalloc for Rust allocations and C `malloc`.
    JemallocUnprefixed,
    /// mimalloc for Rust allocations only.
    Mimalloc,
}

impl Allocator {
    /// The allocator this binary was built with.
    pub const fn active() -> Self {
        if cfg!(all(target_os = "linux", feature = "jemalloc-unprefixed")) {
            Self::JemallocUnprefixed
        } else if cfg!(all(target_os = "linux", feature = "jemalloc")) {
            Self::Jemalloc
        } else if cfg!(all(target_os = "linux", feature = "mimalloc")) {
            Self::Mimalloc
        } else {
            Self::System
        }
    }

    /// The trial variant name, as the Cargo feature spells it.
    pub const fn name(self) -> &'static str {
        match self {
            Self::System => system_allocator_name(),
            Self::Jemalloc => "jemalloc",
            Self::JemallocUnprefixed => "jemalloc-unprefixed",
            Self::Mimalloc => "mimalloc",
        }
    }

    /// The allocator behind C `malloc`, which the C libraries Proxy links use.
    pub const fn c_malloc(self) -> &'static str {
        match self {
            Self::JemallocUnprefixed => "jemalloc",
            Self::System | Self::Jemalloc | Self::Mimalloc => system_allocator_name(),
        }
    }

    /// The environment variable that holds the allocator's runtime settings,
    /// where it reads them from a single variable.
    ///
    /// Prefixed jemalloc reads `_RJEM_MALLOC_CONF`, not `MALLOC_CONF`.
    /// mimalloc reads one `MIMALLOC_<OPTION>` variable per setting instead.
    pub const fn runtime_settings_env(self) -> Option<&'static str> {
        match self {
            Self::Jemalloc => Some("_RJEM_MALLOC_CONF"),
            Self::JemallocUnprefixed => Some("MALLOC_CONF"),
            Self::System | Self::Mimalloc => None,
        }
    }

    /// The allocator library's version, where it reports one.
    pub fn version(self) -> Option<String> {
        match self {
            #[cfg(all(target_os = "linux", feature = "jemalloc"))]
            Self::Jemalloc | Self::JemallocUnprefixed => tikv_jemalloc_ctl::version::read()
                .ok()
                // The C string jemalloc returns keeps its terminating NUL.
                .map(|version| version.trim_end_matches('\0').to_string()),
            _ => None,
        }
    }
}

const fn system_allocator_name() -> &'static str {
    if cfg!(all(target_os = "linux", target_env = "gnu")) {
        "glibc"
    } else {
        "system"
    }
}

/// jemalloc's own memory counts, read through `mallctl`.
#[cfg(all(target_os = "linux", feature = "jemalloc"))]
pub mod jemalloc {
    use tikv_jemalloc_ctl::{epoch, stats};

    /// Bytes jemalloc reports, all as of the same stats epoch.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct Stats {
        /// Bytes in objects the application holds.
        pub allocated: u64,
        /// Bytes in pages that hold objects, so at least `allocated`.
        pub active: u64,
        /// Bytes in physically resident pages that jemalloc maps, including
        /// pages it keeps after the application frees them.
        pub resident: u64,
        /// Bytes in virtual memory jemalloc keeps mapped but has returned to
        /// the operating system. Retained pages do not count towards RSS.
        pub retained: u64,
    }

    /// jemalloc's counts are process-wide, so tests that assert on how they
    /// change hold this lock, or a test allocating on another thread skews them.
    #[cfg(test)]
    pub(crate) static MEASURING: std::sync::Mutex<()> = std::sync::Mutex::new(());

    impl Stats {
        /// Advances jemalloc's stats epoch, then reads the counts, so they are
        /// current rather than a cached snapshot.
        pub fn read() -> Result<Self, tikv_jemalloc_ctl::Error> {
            epoch::advance()?;
            Ok(Self {
                allocated: stats::allocated::read()? as u64,
                active: stats::active::read()? as u64,
                resident: stats::resident::read()? as u64,
                retained: stats::retained::read()? as u64,
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[cfg(not(any(feature = "jemalloc", feature = "mimalloc")))]
    fn a_default_build_uses_the_system_allocator() {
        let allocator = Allocator::active();
        assert_eq!(allocator, Allocator::System);
        if cfg!(all(target_os = "linux", target_env = "gnu")) {
            assert_eq!(allocator.name(), "glibc");
            assert_eq!(allocator.c_malloc(), "glibc");
        }
        assert_eq!(allocator.runtime_settings_env(), None);
    }

    #[test]
    #[cfg(all(
        target_os = "linux",
        feature = "jemalloc",
        not(feature = "jemalloc-unprefixed")
    ))]
    fn a_jemalloc_build_leaves_c_malloc_to_glibc() {
        let allocator = Allocator::active();
        assert_eq!(allocator, Allocator::Jemalloc);
        assert_eq!(allocator.name(), "jemalloc");
        assert_eq!(allocator.c_malloc(), "glibc");
        assert_eq!(allocator.runtime_settings_env(), Some("_RJEM_MALLOC_CONF"));
    }

    #[test]
    #[cfg(all(target_os = "linux", feature = "jemalloc-unprefixed"))]
    fn an_unprefixed_jemalloc_build_also_replaces_c_malloc() {
        let allocator = Allocator::active();
        assert_eq!(allocator, Allocator::JemallocUnprefixed);
        assert_eq!(allocator.name(), "jemalloc-unprefixed");
        assert_eq!(allocator.c_malloc(), "jemalloc");
        assert_eq!(allocator.runtime_settings_env(), Some("MALLOC_CONF"));
    }

    #[test]
    #[cfg(all(target_os = "linux", feature = "mimalloc", not(feature = "jemalloc")))]
    fn a_mimalloc_build_leaves_c_malloc_to_glibc() {
        let allocator = Allocator::active();
        assert_eq!(allocator, Allocator::Mimalloc);
        assert_eq!(allocator.name(), "mimalloc");
        assert_eq!(allocator.c_malloc(), "glibc");
        assert_eq!(allocator.runtime_settings_env(), None);
    }

    #[test]
    #[cfg(all(target_os = "linux", feature = "jemalloc"))]
    fn jemalloc_reports_the_version_it_was_built_from() {
        let version = Allocator::active().version().unwrap();
        assert!(version.starts_with("5."), "unexpected version {version:?}");
        assert!(!version.contains('\0'), "unexpected version {version:?}");
    }

    #[cfg(all(target_os = "linux", feature = "jemalloc"))]
    mod given_jemalloc_stats {
        use super::super::jemalloc::{Stats, MEASURING};

        const SIXTY_FOUR_MIB: usize = 64 * 1024 * 1024;

        #[test]
        fn a_rust_allocation_is_counted_once_the_epoch_advances() {
            let _measuring = MEASURING
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let before = Stats::read().unwrap();
            let block = vec![1u8; SIXTY_FOUR_MIB];
            let during = Stats::read().unwrap();
            drop(block);

            assert!(
                during.allocated >= before.allocated + SIXTY_FOUR_MIB as u64 / 2,
                "allocated went from {} to {} with 64 MiB held",
                before.allocated,
                during.allocated
            );
            assert!(during.active >= during.allocated);
            assert!(during.resident >= during.active);
        }

        #[test]
        #[cfg(feature = "jemalloc-unprefixed")]
        fn a_c_malloc_is_counted_when_jemalloc_replaces_it() {
            extern "C" {
                fn malloc(size: usize) -> *mut std::ffi::c_void;
                fn free(pointer: *mut std::ffi::c_void);
            }
            let _measuring = MEASURING
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let before = Stats::read().unwrap();
            // SAFETY: the block is freed below and never read or written.
            let block = unsafe { malloc(SIXTY_FOUR_MIB) };
            assert!(!block.is_null());
            let during = Stats::read().unwrap();
            // SAFETY: `block` came from `malloc` above and is freed once.
            unsafe { free(block) };

            assert!(
                during.allocated >= before.allocated + SIXTY_FOUR_MIB as u64 / 2,
                "allocated went from {} to {} with a 64 MiB C malloc held",
                before.allocated,
                during.allocated
            );
        }
    }
}
