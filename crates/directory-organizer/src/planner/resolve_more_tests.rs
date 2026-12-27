use super::resolve::{parent_of, path_is_at_or_below, same_folded, source_levels};
use super::resolve::sorted_prefix_hit;

#[test]
fn sorted_prefix_hit_finds_only_interval_start() {
    let sorted = vec!["a/x".to_string(), "ab/y".to_string(), "b/z".to_string()];
    assert!(sorted_prefix_hit(&sorted, "a/"));
    assert!(sorted_prefix_hit(&sorted, "ab/"));
    assert!(!sorted_prefix_hit(&sorted, "a/y"));
    assert!(!sorted_prefix_hit(&sorted, "c/"));
    assert!(!sorted_prefix_hit(&[], "a/"));
    assert!(sorted_prefix_hit(&sorted, ""));
}

#[test]
fn path_boundary_requires_full_segment() {
    assert!(path_is_at_or_below("图片", "图片"));
    assert!(path_is_at_or_below("图片/logo.png", "图片"));
    assert!(!path_is_at_or_below("图片旧/logo.png", "图片"));
    assert!(!path_is_at_or_below("other/图片/logo.png", "图片"));
    assert!(!path_is_at_or_below("a/b", ""));
    assert!(path_is_at_or_below("", ""));
}

#[test]
fn parent_and_fold_helpers() {
    assert_eq!(parent_of("a/b/c.txt"), "a/b");
    assert_eq!(parent_of("a.txt"), "");
    assert_eq!(parent_of(""), "");
    assert!(same_folded("a/b", "a/b"));
    assert!(!same_folded("a/b", "a/c"));
}

#[test]
fn source_levels_strip_adjacent_category_and_collection() {
    // 紧邻的标准大类段被剔除，其余段最近一级在前。
    assert_eq!(source_levels("x/y/文档", false, false), vec!["y", "x"]);
    assert_eq!(source_levels("a/大文件", false, false), vec!["a"]);
    assert_eq!(source_levels("文档", false, false), Vec::<String>::new());
    assert_eq!(source_levels("", false, false), Vec::<String>::new());
    // 非紧邻的同名段不是标准分类层级，保留为普通来源段。
    assert_eq!(source_levels("文档/y", false, false), vec!["y", "文档"]);
}

#[test]
fn source_levels_normalize_collapses_whitespace_and_drops_blank_segments() {
    assert_eq!(
        source_levels(" 客户A /x  y", false, true),
        vec!["x y", "客户A"]
    );
    // 全空白段归一化为空后剔除；不归一化时原样保留为空格段。
    assert_eq!(source_levels("a/   /b", false, true), vec!["b", "a"]);
    assert_eq!(
        source_levels("a/   /b", false, false),
        vec!["b", "   ", "a"]
    );
}

#[test]
fn source_levels_drop_collection_only_when_requested() {
    assert_eq!(source_levels("proj/Git项目集合", true, false), vec!["proj"]);
    assert_eq!(
        source_levels("proj/Git项目集合", false, false),
        vec!["Git项目集合", "proj"]
    );
}
