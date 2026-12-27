//! 转 Markdown 的只读扫描、任务编排与结果落盘（T-07～T-12、T-22～T-25）。

mod formats;
mod media;
mod naming;
mod output;
mod run;
mod scan;
#[rustfmt::skip]
#[warn(
    warnings,
    unused_must_use,
    unreachable_patterns,
    unreachable_pub,
    unused_variables,
    rust_2018_idioms,
    explicit_outlives_requirements,
    elided_lifetimes_in_paths,
    single_use_lifetimes
)]
#[cfg(test)]
mod tests;

pub use formats::{is_common_document_format, supported_document_formats, FormatGroup};
pub use run::{
    confirmed_cancellation, page_readiness, readiness, readiness_for_groups, readiness_for_groups_at,
    readiness_for_groups_cancelable, run, Event, Options, Summary,
};
pub use scan::{check_directories, ScanProgress};

#[cfg(test)]
pub(crate) use run::platform_preflight;

#[cfg(test)]
use {
    formats::{parse_format_rows, selected_xberg_extension, supported_formats},
    media::{convert_media, media_dir_name_reserved},
    naming::{
        case_fold_key, compare_paths, compare_paths_insensitive, markdown_name, occupancy_key,
        path_begins_with, path_equal, OccupiedIndex,
    },
    output::write_new_markdown_cancelable,
    run::scene_unconfirmed,
    scan::scan_cancelable,
};
