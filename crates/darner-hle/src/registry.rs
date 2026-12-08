//! The table of everything we implement.

use std::sync::LazyLock;

use darner_core::FastHashMap;

use crate::modules;

/// One function we implement, under the name the title imports (`#n` for an
/// ordinal).
#[derive(Debug, Clone, Copy)]
pub struct HleExport {
    pub name: &'static str,
    pub address: usize,
}

/// A group of implementations and the DLL names they answer for.
#[derive(Debug)]
pub struct HleModule {
    /// Human-readable name, e.g. "kernel".
    pub name: &'static str,
    /// Lower-case DLL names served. A trailing `*` matches a prefix, which
    /// covers versioned API sets (`api-ms-win-core-libraryloader-l1-2-0.dll`).
    pub dlls: &'static [&'static str],
    pub exports: Vec<HleExport>,
}

impl HleModule {
    pub fn serves(&self, dll: &str) -> bool {
        if !crate::host::is_bare_dll_name(dll) {
            return false;
        }
        self.dlls
            .iter()
            .any(|pattern| match pattern.strip_suffix('*') {
                Some(prefix) => dll
                    .get(..prefix.len())
                    .is_some_and(|head| head.eq_ignore_ascii_case(prefix)),
                None => dll.eq_ignore_ascii_case(pattern),
            })
    }
}

/// Declares an export whose Rust name equals the imported name.
#[macro_export]
macro_rules! hle_export {
    ($f:ident) => {
        $crate::HleExport {
            name: stringify!($f),
            address: $f as *const () as usize,
        }
    };
}

static REGISTRY: LazyLock<Vec<HleModule>> = LazyLock::new(modules::all);

/// All modules we implement.
pub fn registry() -> &'static [HleModule] {
    &REGISTRY
}

static BY_EXPORT: LazyLock<FastHashMap<&'static str, Vec<(usize, usize)>>> = LazyLock::new(|| {
    let modules = registry();
    let total: usize = modules.iter().map(|m| m.exports.len()).sum();
    let mut map: FastHashMap<&'static str, Vec<(usize, usize)>> =
        FastHashMap::with_capacity_and_hasher(total, Default::default());
    for (idx, module) in modules.iter().enumerate() {
        for export in &module.exports {
            map.entry(export.name).or_default().push((idx, export.address));
        }
    }
    map
});

pub(crate) fn lookup(dll: &str, name: &str) -> Option<usize> {
    if !crate::host::is_bare_dll_name(dll) {
        return None;
    }
    let modules = registry();
    BY_EXPORT
        .get(name)?
        .iter()
        .find(|&&(idx, _)| modules[idx].serves(dll))
        .map(|&(_, address)| address)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn export_names_are_unique_per_dll_pattern() {
        for module in registry() {
            let mut names: Vec<_> = module.exports.iter().map(|e| e.name).collect();
            names.sort_unstable();
            let before = names.len();
            names.dedup();
            assert_eq!(
                before,
                names.len(),
                "duplicate export in module {}",
                module.name
            );
        }
    }

    #[test]
    fn api_set_prefix_matching() {
        let m = HleModule {
            name: "t",
            dlls: &["api-ms-win-core-libraryloader-*"],
            exports: vec![],
        };
        assert!(m.serves("API-MS-WIN-CORE-LIBRARYLOADER-L1-2-0.dll"));
        assert!(!m.serves("api-ms-win-core-file-l1-1-0.dll"));
    }
}
