//! Schema v40 wiring index projection and reconstruction.
//!
//! Projects per-file [`WiringAnnotation`]s and export presence into:
//! 1. `file_payloads.wiring_flags` (`INTEGER` bitmask covering every
//!    [`WiringKind`] variant plus two role-classification bits), and
//! 2. `payload_wiring` rows for non-empty `DynamicImport` targets and the
//!    winning file-scoped liveness exemption reason.
//!
//! Every [`WiringKind`] variant is mapped in exhaustive `match` arms so adding
//! a new variant causes a compile error here rather than silent schema drift.

use devmap_extract::model::{file_liveness_of, FileLiveness, WiringAnnotation, WiringKind};

/// Extra flag bit: at least one `WiringKind::RuntimeEntryPoint` annotation
/// whose `details` is NOT a test-harness reason (used by manifest role
/// classification).
pub const WIRING_FLAG_NON_TEST_RUNTIME_ENTRY: i64 = 1 << 24;

/// Extra flag bit: `Extraction::exports` is non-empty (used by manifest role
/// classification for the `core` role).
pub const WIRING_FLAG_HAS_EXPORTS: i64 = 1 << 25;

/// All `WiringKind` variants in bit-position order.
const ALL_WIRING_KINDS: &[WiringKind] = &[
    WiringKind::ScriptEntry,
    WiringKind::TargetRoot,
    WiringKind::Launcher,
    WiringKind::ReExportPackage,
    WiringKind::FrameworkDecorator,
    WiringKind::GeneratedFile,
    WiringKind::Vendored,
    WiringKind::TestFile,
    WiringKind::StructuralExempt,
    WiringKind::RuntimeEntryPoint,
    WiringKind::AllowUnwired,
    WiringKind::DynamicImport,
    WiringKind::ConfigEntryPoint,
    WiringKind::PackageMarker,
    WiringKind::ToolConfig,
    WiringKind::AmbientDeclaration,
    WiringKind::Fixture,
    WiringKind::DirectoryUnit,
    WiringKind::ModulePrivateScope,
];

/// Bitmask bit for one [`WiringKind`] variant.
///
/// Exhaustive match: adding a new `WiringKind` variant forces an explicit bit
/// assignment here.
pub const fn wiring_kind_bit(kind: WiringKind) -> i64 {
    match kind {
        WiringKind::ScriptEntry => 1 << 0,
        WiringKind::TargetRoot => 1 << 1,
        WiringKind::Launcher => 1 << 2,
        WiringKind::ReExportPackage => 1 << 3,
        WiringKind::FrameworkDecorator => 1 << 4,
        WiringKind::GeneratedFile => 1 << 5,
        WiringKind::Vendored => 1 << 6,
        WiringKind::TestFile => 1 << 7,
        WiringKind::StructuralExempt => 1 << 8,
        WiringKind::RuntimeEntryPoint => 1 << 9,
        WiringKind::AllowUnwired => 1 << 10,
        WiringKind::DynamicImport => 1 << 11,
        WiringKind::ConfigEntryPoint => 1 << 12,
        WiringKind::PackageMarker => 1 << 13,
        WiringKind::ToolConfig => 1 << 14,
        WiringKind::AmbientDeclaration => 1 << 15,
        WiringKind::Fixture => 1 << 16,
        WiringKind::DirectoryUnit => 1 << 17,
        WiringKind::ModulePrivateScope => 1 << 18,
    }
}

/// Stable string tag stored in `payload_wiring.kind`.
pub const fn wiring_kind_as_str(kind: WiringKind) -> &'static str {
    match kind {
        WiringKind::ScriptEntry => "ScriptEntry",
        WiringKind::TargetRoot => "TargetRoot",
        WiringKind::Launcher => "Launcher",
        WiringKind::ReExportPackage => "ReExportPackage",
        WiringKind::FrameworkDecorator => "FrameworkDecorator",
        WiringKind::GeneratedFile => "GeneratedFile",
        WiringKind::Vendored => "Vendored",
        WiringKind::TestFile => "TestFile",
        WiringKind::StructuralExempt => "StructuralExempt",
        WiringKind::RuntimeEntryPoint => "RuntimeEntryPoint",
        WiringKind::AllowUnwired => "AllowUnwired",
        WiringKind::DynamicImport => "DynamicImport",
        WiringKind::ConfigEntryPoint => "ConfigEntryPoint",
        WiringKind::PackageMarker => "PackageMarker",
        WiringKind::ToolConfig => "ToolConfig",
        WiringKind::AmbientDeclaration => "AmbientDeclaration",
        WiringKind::Fixture => "Fixture",
        WiringKind::DirectoryUnit => "DirectoryUnit",
        WiringKind::ModulePrivateScope => "ModulePrivateScope",
    }
}

/// Parse a `payload_wiring.kind` string back into a [`WiringKind`].
pub fn wiring_kind_from_str(s: &str) -> Option<WiringKind> {
    match s {
        "ScriptEntry" => Some(WiringKind::ScriptEntry),
        "TargetRoot" => Some(WiringKind::TargetRoot),
        "Launcher" => Some(WiringKind::Launcher),
        "ReExportPackage" => Some(WiringKind::ReExportPackage),
        "FrameworkDecorator" => Some(WiringKind::FrameworkDecorator),
        "GeneratedFile" => Some(WiringKind::GeneratedFile),
        "Vendored" => Some(WiringKind::Vendored),
        "TestFile" => Some(WiringKind::TestFile),
        "StructuralExempt" => Some(WiringKind::StructuralExempt),
        "RuntimeEntryPoint" => Some(WiringKind::RuntimeEntryPoint),
        "AllowUnwired" => Some(WiringKind::AllowUnwired),
        "DynamicImport" => Some(WiringKind::DynamicImport),
        "ConfigEntryPoint" => Some(WiringKind::ConfigEntryPoint),
        "PackageMarker" => Some(WiringKind::PackageMarker),
        "ToolConfig" => Some(WiringKind::ToolConfig),
        "AmbientDeclaration" => Some(WiringKind::AmbientDeclaration),
        "Fixture" => Some(WiringKind::Fixture),
        "DirectoryUnit" => Some(WiringKind::DirectoryUnit),
        "ModulePrivateScope" => Some(WiringKind::ModulePrivateScope),
        _ => None,
    }
}

/// One row to store in `payload_wiring`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectedWiringRow {
    pub kind: WiringKind,
    pub target_symbol: String,
    pub details: String,
}

/// Project one payload's wiring annotations and export presence into
/// `(wiring_flags, payload_wiring_rows)`.
///
/// Only stores `payload_wiring` rows for:
/// 1. `WiringKind::DynamicImport` annotations (preserving `target_symbol` and
///    `details`), and
/// 2. The winning file-scoped liveness exemption (if any, excluding
///    language-derived `DirectoryUnit`) so `file_liveness_of` reproduces the
///    exact `(kind, reason)` without touching `extraction_json`.
pub fn project_wiring(
    file_path: &str,
    language: &str,
    wiring: &[WiringAnnotation],
    has_exports: bool,
) -> (i64, Vec<ProjectedWiringRow>) {
    let mut flags: i64 = 0;
    if has_exports {
        flags |= WIRING_FLAG_HAS_EXPORTS;
    }
    let mut rows: Vec<ProjectedWiringRow> = Vec::new();
    for annotation in wiring {
        flags |= wiring_kind_bit(annotation.kind);
        if annotation.kind == WiringKind::RuntimeEntryPoint
            && !devmap_extract::wiring::is_test_harness_reason(&annotation.details)
        {
            flags |= WIRING_FLAG_NON_TEST_RUNTIME_ENTRY;
        }
        if annotation.kind == WiringKind::DynamicImport {
            rows.push(ProjectedWiringRow {
                kind: WiringKind::DynamicImport,
                target_symbol: annotation.target_symbol.clone(),
                details: annotation.details.clone(),
            });
        }
    }
    if let FileLiveness::Exempt { kind, reason } = file_liveness_of(file_path, language, wiring) {
        if kind != WiringKind::DirectoryUnit {
            rows.push(ProjectedWiringRow {
                kind,
                target_symbol: file_path.to_string(),
                details: reason,
            });
        }
    }
    (flags, rows)
}

/// Reconstruct a [`WiringAnnotation`] list from `file_payloads.wiring_flags`
/// and `payload_wiring` rows.
///
/// Preserves every `DynamicImport` target, the winning file-scoped liveness
/// exemption (with `target_symbol == file_path` and exact `details`), and
/// presence of every `WiringKind` bit in `wiring_flags`.
pub fn reconstruct_wiring(flags: i64, mut rows: Vec<WiringAnnotation>) -> Vec<WiringAnnotation> {
    if flags == 0 && rows.is_empty() {
        return rows;
    }
    for &kind in ALL_WIRING_KINDS {
        if (flags & wiring_kind_bit(kind)) != 0 && !rows.iter().any(|w| w.kind == kind) {
            rows.push(WiringAnnotation {
                kind,
                target_symbol: String::new(),
                details: String::new(),
            });
        }
    }
    rows
}

/// Whether `wiring_flags` marks the file as an entry root (`ScriptEntry`,
/// `FrameworkDecorator`, `TargetRoot`, or `ToolConfig`).
pub const fn wiring_flags_is_entry_root(flags: i64) -> bool {
    const MASK: i64 = wiring_kind_bit(WiringKind::ScriptEntry)
        | wiring_kind_bit(WiringKind::FrameworkDecorator)
        | wiring_kind_bit(WiringKind::TargetRoot)
        | wiring_kind_bit(WiringKind::ToolConfig);
    (flags & MASK) != 0
}

/// Whether `wiring_flags` marks the file as a non-authoring importer
/// (`TestFile`, `Vendored`, or `GeneratedFile`).
pub const fn wiring_flags_is_non_authoring(flags: i64) -> bool {
    const MASK: i64 = wiring_kind_bit(WiringKind::TestFile)
        | wiring_kind_bit(WiringKind::Vendored)
        | wiring_kind_bit(WiringKind::GeneratedFile);
    (flags & MASK) != 0
}

/// Whether `wiring_flags` marks the file as a test or fixture (`TestFile` or
/// `Fixture`).
pub const fn wiring_flags_is_test_or_fixture(flags: i64) -> bool {
    const MASK: i64 = wiring_kind_bit(WiringKind::TestFile) | wiring_kind_bit(WiringKind::Fixture);
    (flags & MASK) != 0
}

/// Whether `wiring_flags` carries entry wiring for `unwired_candidates`
/// (`RuntimeEntryPoint`, `ConfigEntryPoint`, `FrameworkDecorator`, `Launcher`,
/// or `ScriptEntry`).
pub const fn wiring_flags_has_entry_wiring_for_unwired(flags: i64) -> bool {
    const MASK: i64 = wiring_kind_bit(WiringKind::RuntimeEntryPoint)
        | wiring_kind_bit(WiringKind::ConfigEntryPoint)
        | wiring_kind_bit(WiringKind::FrameworkDecorator)
        | wiring_kind_bit(WiringKind::Launcher)
        | wiring_kind_bit(WiringKind::ScriptEntry);
    (flags & MASK) != 0
}

/// Whether `wiring_flags` carries entry wiring for manifest role classification
/// (`ScriptEntry`, `TargetRoot`, `ToolConfig`, `Launcher`, `ConfigEntryPoint`,
/// or non-test-harness `RuntimeEntryPoint`).
pub const fn wiring_flags_has_entry_wiring_for_role(flags: i64) -> bool {
    const MASK: i64 = wiring_kind_bit(WiringKind::ScriptEntry)
        | wiring_kind_bit(WiringKind::TargetRoot)
        | wiring_kind_bit(WiringKind::ToolConfig)
        | wiring_kind_bit(WiringKind::Launcher)
        | wiring_kind_bit(WiringKind::ConfigEntryPoint)
        | WIRING_FLAG_NON_TEST_RUNTIME_ENTRY;
    (flags & MASK) != 0
}

/// Whether `wiring_flags` carries `FrameworkDecorator`.
pub const fn wiring_flags_has_framework_decorator(flags: i64) -> bool {
    (flags & wiring_kind_bit(WiringKind::FrameworkDecorator)) != 0
}

/// Whether `wiring_flags` records non-empty `Extraction::exports`.
pub const fn wiring_flags_has_exports(flags: i64) -> bool {
    (flags & WIRING_FLAG_HAS_EXPORTS) != 0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_wiring_kind_round_trips_and_has_distinct_bit() {
        let mut used_bits: i64 = 0;
        for &kind in ALL_WIRING_KINDS {
            let bit = wiring_kind_bit(kind);
            assert_eq!(bit.count_ones(), 1, "{kind:?} must map to a single bit");
            assert_eq!(used_bits & bit, 0, "{kind:?} collided on bit {bit:#x}");
            used_bits |= bit;
            assert_eq!(
                wiring_kind_from_str(wiring_kind_as_str(kind)),
                Some(kind),
                "{kind:?} string tag must round-trip"
            );
        }
        assert_eq!(used_bits & WIRING_FLAG_NON_TEST_RUNTIME_ENTRY, 0);
        assert_eq!(used_bits & WIRING_FLAG_HAS_EXPORTS, 0);
    }
}
