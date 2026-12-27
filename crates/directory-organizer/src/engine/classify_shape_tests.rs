//! 覆盖 C-05 / C-14 / C-15 / C-16～C-21：固定归类「大类」一级结构 +「Git项目集合」
//! 的标准形态、来源前缀与短哈希消解、超长名截短与幂等。用例直接复刻合同
//! C-15 的附录示例（子目录分趟整理后整理父目录），期望值来自合同，不由实现反推。
// 测试内 unwrap/expect 由工作区 clippy.toml 允许：断言失败即测试失败。
#![allow(clippy::many_single_char_names)]

use super::test_support::Fixture;
use super::*;
use jchtools_file_core::{control::Context, rules};
use std::{collections::BTreeSet, fs};

fn digest8(rel: &str) -> String {
    rules::path_digest(rel, 8)
}

/// 合同 C-15 (1) 的原始目录树（内容互不相同，不做去重删除）。
const LONG_NAME: &str = "芯片研发中心第一联合研发重大专项技术合作合同及全部附件资料非常非常长的归档文件名称副本2026.pdf";
/// C-20 触发后主体截到 25 个 UTF-16 单元的前段（超长名两例共用）。
const LONG_CUT: &str = "芯片研发中心第一联合研发重大专项技术合作合同及全部";

fn seed_standard_tree(f: &Fixture) {
    // a/b：工作资料 / 客户A / 客户B / 华东 / 华南 / 超长路径 / code
    f.write_now("b/工作资料/年报/年度报告.pdf", b"annual-b");
    f.write_now("b/工作资料/年报/产品说明 (1).pdf", b"spec-copy");
    f.write_now("b/工作资料/年报/产品说明_1.pdf", b"spec-one");
    f.write_now("b/工作资料/图片/logo.png", b"logo-b");
    f.write_now("b/工作资料/图片/截图 (2).png", b"shot-b");
    f.write_now("b/客户A/合同.pdf", b"contract-a");
    f.write_now("b/客户A/报价.xlsx", b"quote-a");
    f.write_now("b/客户A/logo.png", b"logo-a2");
    f.write_now("b/客户B/合同.pdf", b"contract-b");
    f.write_now("b/客户B/报价.xlsx", b"quote-b");
    f.write_now("b/客户B/demo.mp4", b"demo-b");
    f.write_now("b/华东/客户A/正式版/方案.pdf", b"plan-east");
    f.write_now("b/华南/客户A/正式版/方案.pdf", b"plan-south");
    f.write_now(
        &format!("b/超长事业部_芯片研发中心_第一联合研发重大专项/超长名称_上海联合研发团队_第一项目组/超长名称_客户正式交付资料/{LONG_NAME}"),
        b"long-b",
    );
    f.git("b/code/tools");
    f.write_now("b/code/tools/src/main.rs", b"fn main(){}");
    f.git("b/code/project-alpha");
    f.write_now("b/code/project-alpha/README.md", b"alpha");
    // a/c：下载 / 项目资料 / 华东 / 超长路径 / github
    f.write_now("c/下载/年度报告.pdf", b"annual-c");
    f.write_now("c/下载/安装说明.pdf", b"install");
    f.write_now("c/下载/截图 (1).png", b"shot-c");
    f.write_now("c/下载/demo.mp4", b"demo-c");
    f.write_now("c/项目资料/客户A/合同.pdf", b"contract-a2");
    f.write_now("c/项目资料/客户A/需求.docx", b"req");
    f.write_now("c/项目资料/客户C/合同.pdf", b"contract-c");
    f.write_now("c/项目资料/客户C/报价.xlsx", b"quote-c");
    f.write_now("c/华东/客户A/正式版/方案.pdf", b"plan-east2");
    f.write_now(
        &format!("c/超长事业部_芯片研发中心_第二联合研发重大专项/超长名称_深圳联合研发团队_第二项目组/超长名称_客户正式交付资料/{LONG_NAME}"),
        b"long-c",
    );
    f.git("c/github/tools");
    f.write_now("c/github/tools/src/main.py", b"print()");
    f.git("c/github/project-beta");
    f.write_now("c/github/project-beta/package.json", b"{}");
}

// 覆盖 C-05 / C-14 / C-15 (2)：整理子目录 b 的标准形态（一级大类）。
#[test]
fn organize_subtree_b_matches_contract_shape() {
    let f = Fixture::new();
    // b 作为根：内容与合同 (1) 的 a/b 相同，但根即 b 本身（“整理 a/b”）。
    f.write_now("工作资料/年报/年度报告.pdf", b"annual-b");
    f.write_now("工作资料/年报/产品说明 (1).pdf", b"spec-copy");
    f.write_now("工作资料/年报/产品说明_1.pdf", b"spec-one");
    f.write_now("工作资料/图片/logo.png", b"logo-b");
    f.write_now("工作资料/图片/截图 (2).png", b"shot-b");
    f.write_now("客户A/合同.pdf", b"contract-a");
    f.write_now("客户A/报价.xlsx", b"quote-a");
    f.write_now("客户A/logo.png", b"logo-a2");
    f.write_now("客户B/合同.pdf", b"contract-b");
    f.write_now("客户B/报价.xlsx", b"quote-b");
    f.write_now("客户B/demo.mp4", b"demo-b");
    f.write_now("华东/客户A/正式版/方案.pdf", b"plan-east");
    f.write_now("华南/客户A/正式版/方案.pdf", b"plan-south");
    f.write_now(
        &format!("超长事业部_芯片研发中心_第一联合研发重大专项/超长名称_上海联合研发团队_第一项目组/超长名称_客户正式交付资料/{LONG_NAME}"),
        b"long-b",
    );
    f.git("code/tools");
    f.write_now("code/tools/src/main.rs", b"fn main(){}");
    f.git("code/project-alpha");
    f.write_now("code/project-alpha/README.md", b"alpha");

    let task = f.plan_default();
    Fixture::apply(&task);
    assert_eq!(task.summary.planned_git, 2, "两个 Git 项目都应整体移入集合");

    // C-05 一级结构：文件直接落在大类下。
    assert!(f.exists("文档/年度报告.pdf"));
    let h_copy = digest8("工作资料/年报/产品说明 (1).pdf");
    let h_plain = digest8("工作资料/年报/产品说明_1.pdf");
    // C-19：来源同级同名同目标 → 最近一级来源 + 主体 + 短哈希。
    assert!(
        f.exists(&format!("文档/年报_产品说明_1_{h_copy}.pdf")),
        "实际内容见下方断言"
    );
    assert!(f.exists(&format!("文档/年报_产品说明_1_{h_plain}.pdf")));
    assert!(f.exists("文档/客户A_合同.pdf"), "同名文件按来源前缀消解");
    assert!(f.exists("文档/客户B_合同.pdf"));
    assert!(f.exists("文档/客户A_报价.xlsx"));
    assert!(f.exists("文档/客户B_报价.xlsx"));
    // C-18：两级来源仍冲突时升到第三级（华东_/华南_）。
    assert!(f.exists("文档/华东_客户A_正式版_方案.pdf"));
    assert!(f.exists("文档/华南_客户A_正式版_方案.pdf"));
    // 紧邻「图片」段按 C-18 剔除 → 剩余来源「工作资料」作前缀。
    assert!(f.exists("图片/工作资料_logo.png"));
    assert!(f.exists("图片/客户A_logo.png"));
    // C-08/附录 B：(2) → _2。
    assert!(f.exists("图片/截图_2.png"));
    assert!(f.exists("视频/demo.mp4"));
    // 未冲突的超长文件保持原名（C-20：40 不是全体文件强制改名阈值）。
    assert!(f.exists(&format!("文档/{LONG_NAME}")));
    // C-14：项目平铺进集合、目录名不变；内容整树保留。
    assert!(f.root.join("Git项目集合/tools/.git").is_dir());
    assert!(f.root.join("Git项目集合/tools/src/main.rs").is_file());
    assert!(f.root.join("Git项目集合/project-alpha/.git").is_dir());
    // H-05/C-07：搬空的中间目录全部消失。
    assert!(!f.root.join("工作资料").exists());
    assert!(!f.root.join("客户A").exists());
    assert!(!f.root.join("华东").exists());
    assert!(!f.root.join("code").exists());
    // C-05：根下只有大类与集合容器；大类内没有任何子目录（严格一级）。
    assert_eq!(
        f.subdirs(""),
        BTreeSet::from([
            "文档".into(),
            "图片".into(),
            "视频".into(),
            "Git项目集合".into()
        ])
    );
    for category in ["文档", "图片", "视频"] {
        assert!(
            f.subdirs(category).is_empty(),
            "大类 {category} 内不得出现任何第二级分类目录"
        );
    }
}

// 覆盖 C-15 (1)→(4)：先 b/c 后父目录 a 的完整重组与最终形态。
#[test]
fn organize_parent_after_children_rebuilds_standard_shape() {
    let f = Fixture::new();
    seed_standard_tree(&f);
    // 第一趟：整理 a/b。
    {
        let task = prepare_at(
            &f.root.join("b"),
            Config::default(),
            Context::default(),
            &f.state,
        )
        .unwrap();
        Fixture::apply(&task);
    }
    assert!(f.exists("b/文档/年度报告.pdf"));
    assert!(f.root.join("b/Git项目集合/tools/.git").is_dir());
    // 第二趟：整理 a/c。
    {
        let task = prepare_at(
            &f.root.join("c"),
            Config::default(),
            Context::default(),
            &f.state,
        )
        .unwrap();
        Fixture::apply(&task);
    }
    assert!(f.exists("c/文档/年度报告.pdf"));
    assert!(f.exists("c/文档/安装说明.pdf"));
    assert!(f.exists("c/文档/客户A_合同.pdf"));
    assert!(f.exists("c/图片/截图_1.png"));
    // 第三趟：整理父目录 a。
    let task = f.plan_default();
    Fixture::apply(&task);

    // —— 合同 (4) 的最终形态（一级大类 + 来源前缀消解） ——
    assert!(f.exists("文档/b_年度报告.pdf"));
    assert!(f.exists("文档/c_年度报告.pdf"));
    assert!(f.exists("文档/安装说明.pdf"), "只来自 c 的不冲突，保持原名");
    assert!(f.exists("文档/需求.docx"));
    assert!(
        f.exists("图片/工作资料_logo.png"),
        "无新冲突的历史消解名原样保留"
    );
    assert!(f.exists("图片/客户A_logo.png"));
    assert!(f.exists("文档/b_客户A_合同.pdf"));
    assert!(f.exists("文档/c_客户A_合同.pdf"));
    assert!(f.exists("文档/客户B_合同.pdf"), "不得为形式统一全部加前缀");
    assert!(f.exists("文档/客户C_合同.pdf"));
    assert!(f.exists("文档/客户A_报价.xlsx"));
    assert!(f.exists("文档/客户B_报价.xlsx"));
    assert!(f.exists("文档/报价.xlsx"));
    assert!(f.exists("文档/华东_客户A_正式版_方案.pdf"));
    assert!(f.exists("文档/华南_客户A_正式版_方案.pdf"));
    assert!(f.exists("文档/方案.pdf"));
    assert!(f.exists("图片/截图_1.png"));
    assert!(f.exists("图片/截图_2.png"));
    assert!(f.exists("视频/b_demo.mp4"));
    assert!(f.exists("视频/c_demo.mp4"));
    // 超长文件：同目标同名 → C-20 截短为主体前段 + 摘要（来源段去掉）；
    // C-19 摘要输入是“分析开始时”的原始完整路径（前一趟的落位路径）。
    let dig_b = digest8(&format!("b/文档/{LONG_NAME}"));
    let dig_c = digest8(&format!("c/文档/{LONG_NAME}"));
    let cut_b = format!("文档/{LONG_CUT}_{dig_b}.pdf");
    let cut_c = format!("文档/{LONG_CUT}_{dig_c}.pdf");
    assert!(f.exists(&cut_b), "b 超长文件截短+摘要：{cut_b}");
    assert!(f.exists(&cut_c), "c 超长文件截短+摘要：{cut_c}");
    // Git 项目：同名 tools 按来源消解，其余保持原名；平铺在根的集合下。
    assert!(f.root.join("Git项目集合/b_tools/.git").is_dir());
    assert!(f.root.join("Git项目集合/b_tools/src/main.rs").is_file());
    assert!(f.root.join("Git项目集合/c_tools/src/main.py").is_file());
    assert!(f.root.join("Git项目集合/project-alpha/.git").is_dir());
    assert!(f
        .root
        .join("Git项目集合/project-beta/package.json")
        .is_file());
    // C-15：中间目录（含上一轮的子级大类目录与集合目录）全部消失，无重复叠加。
    assert!(!f.root.join("b").exists());
    assert!(!f.root.join("c").exists());
    assert!(!f.root.join("Git项目集合/Git项目集合").exists());
    assert_eq!(
        f.subdirs(""),
        BTreeSet::from([
            "文档".into(),
            "图片".into(),
            "视频".into(),
            "Git项目集合".into()
        ]),
        "根下只有大类与集合容器"
    );
    for category in ["文档", "图片", "视频"] {
        assert!(
            f.subdirs(category).is_empty(),
            "大类 {category} 下不得出现任何第二级分类目录"
        );
    }
    // (6) 禁止的形态：无套娃、无功能/年月层级。
    assert!(!f.exists("文档/合同/客户A_合同.pdf"));
    assert!(!f.exists("文档/年度报告/b_年度报告.pdf"));
    assert!(!f.root.join("文档/2026").exists());
    // (5) 幂等：马上再次整理 a，不再产生任何文件操作。
    let again = f.plan_default();
    assert_eq!(again.summary.planned_move, 0, "已就位项不再移动");
    assert_eq!(again.summary.planned_delete, 0);
    assert_eq!(again.summary.planned_git, 0);
    assert_eq!(again.summary.planned_empty, 0);
    // 连续第三次整理仍幂等（C-05/C-21 确定性）。
    let third = f.plan_default();
    assert_eq!(third.summary.planned_move, 0);
}

// 覆盖 C-05：普通文件只按扩展名进入一级大类（用户示例口径）。
#[test]
fn simple_files_land_directly_in_category() {
    let f = Fixture::new();
    f.write_now("a.pdf", b"pdf");
    f.write_now("b.docx", b"docx");
    f.write_now("x.png", b"png");
    f.write_now("y.mp4", b"mp4");
    f.write_now("z.mp3", b"mp3");
    f.write_now("w.zip", b"zip");
    f.write_now("unknown.odg", b"odg");
    let task = f.plan_default();
    Fixture::apply(&task);
    assert!(f.exists("文档/a.pdf"));
    assert!(f.exists("文档/b.docx"));
    assert!(f.exists("图片/x.png"));
    assert!(f.exists("视频/y.mp4"));
    assert!(f.exists("音频/z.mp3"));
    assert!(f.exists("压缩包/w.zip"));
    // 附录 A：未匹配扩展名 → 「其他」大类（一级，不是任何大类下的兜底目录）。
    assert!(f.exists("其他/unknown.odg"));
    for category in ["文档", "图片", "视频", "音频", "压缩包", "其他"] {
        assert!(f.subdirs(category).is_empty(), "{category} 必须严格一级");
    }
    // 源文件已不在根直接层（全部移入大类）。
    assert!(!f.exists("a.pdf"));
}

// 覆盖 C-05（旧版两级结构不是标准形态：重新整理时拉平，遗留功能目录名只作来源前缀）。
#[test]
fn legacy_two_level_tree_is_flattened() {
    let f = Fixture::new();
    // 旧版「大类/功能分类」与「大类/其他」输出：文件全部拉平到大类下。
    f.write_now("文档/MBIST/report.pdf", b"r");
    f.write_now("文档/其他/notes.txt", b"n");
    f.write_now("图片/DEMO/demo.mp4", b"d");
    let task = f.plan_default();
    Fixture::apply(&task);
    assert!(f.exists("文档/report.pdf"), "无冲突时不加前缀，直接落大类");
    assert!(f.exists("文档/notes.txt"));
    assert!(f.exists("视频/demo.mp4"), "按扩展名重新判大类");
    for category in ["文档", "视频"] {
        assert!(f.subdirs(category).is_empty());
    }
    // 「图片」内容全部移走后按 C-07 消失，不再保留空大类目录。
    assert!(!f.root.join("图片").exists());
    // 遗留功能目录名在同名冲突时作为普通来源目录参与消解（C-18）。
    let g = Fixture::new();
    g.write_now("b/文档/MBIST/规格.pdf", b"1");
    g.write_now("c/文档/AMBA/规格.pdf", b"2");
    let task = g.plan_default();
    Fixture::apply(&task);
    assert!(g.exists("文档/MBIST_规格.pdf"));
    assert!(g.exists("文档/AMBA_规格.pdf"));
    assert!(g.subdirs("文档").is_empty());
    // 拉平后幂等。
    let again = g.plan_default();
    assert_eq!(again.summary.planned_move, 0);
}

// 覆盖 C-17（回归：唯一已就位项的派生名尚未物化时先保护其规范化后名称——
// 本项就地改名物化派生名，新移入项消解；不得双方都摘要化）
#[test]
fn in_place_unmaterialized_name_is_protected_against_newcomer() {
    let f = Fixture::new();
    f.write_now("文档/报告 (1).pdf", b"paren"); // 已就位，派生名 报告_1.pdf 未物化
    f.write_now("报告_1.pdf", b"plain"); // 根下移入项，无来源前缀
    let task = f.plan_default();
    Fixture::apply(&task);
    let mut entries: Vec<String> = fs::read_dir(f.root.join("文档"))
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    entries.sort();
    assert_eq!(entries.len(), 2, "两个文件都落位：{entries:?}");
    assert!(
        entries.contains(&"报告_1.pdf".to_string()),
        "已就位项以就地改名物化派生名（C-17 先保护其规范化后名称）：{entries:?}"
    );
    let other = entries.iter().find(|n| n.as_str() != "报告_1.pdf").unwrap();
    let dig = digest8("报告_1.pdf");
    assert!(
        other.starts_with("报告_1_") && other.contains(&dig),
        "新移入项按 C-19 摘要消解：{other}（digest {dig}）"
    );
    // 幂等：再次整理不再改名。
    let again = f.plan_default();
    assert_eq!(again.summary.planned_move, 0);
    Fixture::apply(&again);
    let mut entries2: Vec<String> = fs::read_dir(f.root.join("文档"))
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    entries2.sort();
    assert_eq!(entries, entries2);
}

// 覆盖 C-17 / 附录 E：目标大类目录已有「报告 (1).pdf」与「报告_1.pdf」统一消解，
// 且再次整理不再改名（幂等）。
#[test]
fn in_place_normalized_collision_resolves_once_and_stays() {
    let f = Fixture::new();
    f.write_now("文档/报告 (1).pdf", b"a");
    f.write_now("文档/报告_1.pdf", b"b");
    let task = f.plan_default();
    Fixture::apply(&task);
    // 两个已就位项规范化后同名 → 双方统一消解（附录 E；紧邻「文档」段已剔除，
    // 摘要形式无来源段），不覆盖、任何一个都不得独占规范化名。
    let mut entries: Vec<String> = fs::read_dir(f.root.join("文档"))
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    entries.sort();
    assert_eq!(entries.len(), 2, "两个文件都在，无覆盖：{entries:?}");
    let digest_paren = digest8("文档/报告 (1).pdf");
    let digest_plain = digest8("文档/报告_1.pdf");
    let expected_paren = format!("报告_1_{digest_paren}.pdf");
    let expected_plain = format!("报告_1_{digest_plain}.pdf");
    assert!(
        entries.contains(&expected_paren) && entries.contains(&expected_plain),
        "两个已就位项都按 C-19 摘要消解，无人独占规范化名：{entries:?}\
         （期望 {expected_paren} 与 {expected_plain}）"
    );
    // 再次整理：不再改名（C-16/附录 E 幂等）。
    let again = f.plan_default();
    assert_eq!(again.summary.planned_move, 0);
    Fixture::apply(&again);
    let mut entries2: Vec<String> = fs::read_dir(f.root.join("文档"))
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    entries2.sort();
    assert_eq!(entries, entries2);
}

// 覆盖 C-17：固定容器被普通文件占用时不挪走占用项，依赖项失败保留源项（S-01）。
#[test]
fn occupied_category_container_keeps_source_items() {
    let f = Fixture::new();
    f.write_now("报告.pdf", b"pdf");
    // 「文档」被普通文件占用：依赖「文档」容器的归类全部失败并保留源项。
    fs::write(f.root.join("文档"), b"not a directory").unwrap();
    let task = f.plan_default();
    // S-01 / 附录 E：固定容器占用项必须原位保留，不能借普通归类将其挪走。
    assert_eq!(task.summary.planned_move, 0);
    // 必须真正执行：磁盘态断言在只读的分析阶段恒为真，检验不了执行器的
    // 「不删除占用项、失败保留源项」行为（S-01/附录 E）。
    Fixture::apply(&task);
    assert_eq!(
        fs::read(f.root.join("文档")).unwrap(),
        b"not a directory",
        "固定容器占用文件必须原位、原内容保留"
    );
    assert!(
        f.exists("报告.pdf"),
        "依赖被占用容器的项执行后必须保留在原位置（S-01）"
    );
    assert_eq!(fs::read(f.root.join("报告.pdf")).unwrap(), b"pdf");
    assert!(
        !f.root.join("其他/文档").exists(),
        "不得通过普通归类挪走固定容器占用项"
    );
}

// 覆盖 H-06 / C-14：已在本次根「Git项目集合」下的项目不再移动（幂等、不自嵌套）。
#[test]
fn collection_under_root_is_stable_across_reruns() {
    let f = Fixture::new();
    f.git("Git项目集合/proj");
    f.write_now("Git项目集合/proj/README.md", b"r");
    f.write_now("note.txt", b"n");
    let task = f.plan_default();
    assert_eq!(task.summary.planned_git, 0, "已就位项目不再移动");
    assert!(!f.exists("Git项目集合/Git项目集合/proj/README.md"));
    assert_eq!(task.summary.planned_move, 1, "只有 note.txt 待归类");
    // 必须执行后再验证幂等：只分析就断言磁盘状态在本项目「分析只读」下恒为真。
    Fixture::apply(&task);
    assert!(
        f.root.join("文档").join("note.txt").is_file(),
        "普通文件照常归类"
    );
    assert!(
        f.root
            .join("Git项目集合")
            .join("proj")
            .join(".git")
            .is_dir(),
        "集合内项目原样保留"
    );
    assert!(
        !f.root.join("Git项目集合").join("Git项目集合").exists(),
        "不自嵌套"
    );
    let again = f.plan_default();
    assert_eq!(again.summary.planned_git, 0, "再次整理：项目仍不移动");
    assert_eq!(again.summary.planned_move, 0, "再次整理：无待归类文件");
}

// 覆盖 C-14 / 附录 E：集合容器被文件占用时项目保留原位。
#[test]
fn git_collection_blocked_by_file_keeps_projects() {
    let f = Fixture::new();
    f.git("proj");
    f.write_now("proj/src/a.rs", b"a");
    fs::write(f.root.join("Git项目集合"), b"occupied").unwrap();
    let task = f.plan_default();
    assert_eq!(task.summary.planned_git, 0);
    assert_eq!(task.summary.planned_move, 0, "占用集合容器的文件也不得挪走");
    // S-01：执行后既保留占用文件，也保留无法归类的整个项目。
    Fixture::apply(&task);
    assert_eq!(
        fs::read(f.root.join("Git项目集合")).unwrap(),
        b"occupied",
        "固定集合容器的占用文件必须原位、原内容保留"
    );
    assert!(f.root.join("proj/.git").is_dir(), "原项目保留在原位置");
    assert!(f.root.join("proj/src/a.rs").is_file(), "项目内容原样保留");
    assert_eq!(fs::read(f.root.join("proj/src/a.rs")).unwrap(), b"a");
    assert!(
        !f.root.join("其他/Git项目集合").exists(),
        "不得通过普通归类挪走集合容器占用项"
    );
    assert!(
        !f.root.join("Git项目集合").is_dir(),
        "计划为 0：执行不得新建集合并挪入项目"
    );
}

// 覆盖 C-05 / C-21：归类移动保留时间戳；重复整理仍判已就位、不再移动。
#[test]
fn reorganized_files_stay_in_place_without_moves() {
    let f = Fixture::new();
    let source = f.write_now("old/资料.pdf", b"x");
    let before = fs::metadata(&source).unwrap();
    let created = before.created().unwrap();
    let modified = before.modified().unwrap();
    let task = f.plan_default();
    Fixture::apply(&task);
    assert!(f.exists("文档/资料.pdf"));
    let after = fs::metadata(f.root.join("文档/资料.pdf")).unwrap();
    assert_eq!(after.created().unwrap(), created, "C-21：保留创建时间");
    assert_eq!(after.modified().unwrap(), modified, "C-21：保留修改时间");
    assert_eq!(fs::read(f.root.join("文档/资料.pdf")).unwrap(), b"x");
    let again = f.plan_default();
    assert_eq!(again.summary.planned_move, 0, "无变化 → 仍判已就位");
}

// 覆盖 C-06：大文件命中后优先进入「大文件」大类（同为一级结构）。
#[test]
fn large_files_take_priority_over_extension_category() {
    let f = Fixture::new();
    let cfg = Config {
        large_files: true,
        large_threshold_bytes: 1024,
        ..Config::default()
    };
    f.write_now("big.bin", &[7u8; 2048]);
    f.write_now("small.pdf", b"p");
    let task = prepare_at(&f.root, cfg, Context::default(), &f.state).unwrap();
    Fixture::apply(&task);
    assert!(f.exists("大文件/big.bin"));
    assert!(f.exists("文档/small.pdf"));
    assert!(f.subdirs("大文件").is_empty());
}

// 覆盖 C-05：主体全是噪声（日期编号）的文件名不影响按扩展名归类。
#[test]
fn noise_only_name_lands_with_original_name() {
    let f = Fixture::new();
    f.write_now("2026-05-10.pdf", b"x");
    let task = f.plan_default();
    Fixture::apply(&task);
    assert!(f.exists("文档/2026-05-10.pdf"), "实际文件名不被改写");
}

// 覆盖 C-18 / C-19：同目录内不同来源的同名文件最少级数消解 + 摘要兜底。
#[test]
fn minimal_level_prefixes_and_digest_fallback() {
    let f = Fixture::new();
    f.write_now("x/合同.pdf", b"1");
    f.write_now("y/合同.pdf", b"2");
    f.write_now("合同.pdf", b"3");
    let task = f.plan_default();
    Fixture::apply(&task);
    // k=1 即互不相同：x_合同 / y_合同 / 合同（根文件无来源段，保持原名）。
    assert!(f.exists("文档/x_合同.pdf"));
    assert!(f.exists("文档/y_合同.pdf"));
    assert!(f.exists("文档/合同.pdf"));
    let f4 = Fixture::new();
    f4.write_now("same/报表.pdf", b"1");
    f4.write_now("same/nested/报表.pdf", b"2");
    let task4 = f4.plan_default();
    Fixture::apply(&task4);
    // k=1：same_报表 vs nested_报表 已互不相同，不进入摘要。
    assert!(f4.exists("文档/same_报表.pdf"));
    assert!(f4.exists("文档/nested_报表.pdf"));
    let _ = task;
}

// 覆盖 H-06：祖先直接含 .git 时目录整理拒绝整次处理（附录 E）。
#[test]
fn root_inside_git_project_is_rejected() {
    let f = Fixture::new();
    f.git("proj");
    f.write_now("proj/data/a.txt", b"a");
    let result = prepare_at(
        &f.root.join("proj/data"),
        Config::default(),
        Context::default(),
        &f.state,
    );
    assert!(result.is_err(), "所选根位于 Git 项目内必须拒绝整次处理");
}

// 覆盖 H-06 / U-13：拒绝信息里的 Git 项目路径必须以普通盘符路径呈现，
// 不得把 canonicalize 的 `\?\` 扩展前缀透给用户（展示规则见 platform::display_path_text）。
#[test]
fn h06_rejection_message_shows_plain_display_path() {
    let f = Fixture::new();
    f.git("proj");
    f.write_now("proj/data/a.txt", b"a");
    let canonical = fs::canonicalize(f.root.join("proj/data")).unwrap();
    let error = jchtools_file_core::fsutil::root_inside_git_project(&canonical)
        .expect_err("位于 Git 项目内的目录必须被拒绝");
    let message = format!("{error:#}");
    assert!(
        !message.contains("\\?\\"),
        "拒绝信息不得泄漏扩展路径前缀：{message}"
    );
    assert!(
        message.contains("proj"),
        "拒绝信息应包含可读项目路径：{message}"
    );
}

// 覆盖 C-09 / X-07：「解压失败」目录整树保留，不参与归类与清理。
#[test]
fn quarantine_tree_is_left_alone() {
    let f = Fixture::new();
    f.write_now("解压失败/broken.zip", b"zip");
    f.write_now("normal.txt", b"n");
    let task = f.plan_default();
    Fixture::apply(&task);
    assert!(f.exists("解压失败/broken.zip"), "隔离容器内容不参与处理");
    assert!(f.exists("文档/normal.txt"));
    assert!(!f.root.join("解压失败").join("文档").exists());
}

// 覆盖 C-17 / C-19 / C-20 / C-21：无来源摘要候选为 39 单元时保留完整主体。
#[test]
fn in_place_digest_below_threshold_preserves_full_stem() {
    let f = Fixture::new();
    let stem = "abcdefghijklmnopqrstuvwxyz";
    let first = format!("文档/{stem}.pdf");
    let second = format!("文档/{stem} - Copy.pdf");
    f.write_now(&first, b"first");
    f.write_now(&second, b"second");
    let task = f.plan_default();
    Fixture::apply(&task);
    for (source, contents) in [
        (&first, b"first".as_slice()),
        (&second, b"second".as_slice()),
    ] {
        let target = format!("文档/{stem}_{}.pdf", digest8(source));
        assert_eq!(fs::read(f.root.join(target)).unwrap(), contents);
        assert!(!f.root.join(source).exists());
    }
    let again = f.plan_default();
    assert_eq!(
        again.summary.planned_move, 0,
        "完整主体摘要名再次整理不改变"
    );
}

// 覆盖 C-19 / C-20 / C-21：来源加完整主体的摘要名超 40 时，先去掉来源。
#[test]
fn same_source_digest_over_threshold_drops_source_prefix() {
    let f = Fixture::new();
    let stem = "abcdefghijklmnopqrstuvwxyz";
    let first = format!("a/{stem}.pdf");
    let second = format!("a/{stem} - Copy.pdf");
    f.write_now(&first, b"first");
    f.write_now(&second, b"second");
    let task = f.plan_default();
    Fixture::apply(&task);
    for (source, contents) in [
        (&first, b"first".as_slice()),
        (&second, b"second".as_slice()),
    ] {
        let target = format!("文档/abcdefghijklmnopqrstuvwxy_{}.pdf", digest8(source));
        assert_eq!(fs::read(f.root.join(target)).unwrap(), contents);
        assert!(!f.root.join(source).exists());
    }
    assert!(!f.root.join("a").exists(), "搬空来源目录应清理");
    let again = f.plan_default();
    assert_eq!(again.summary.planned_move, 0, "截短摘要名再次整理不改变");
}

// 覆盖 C-08 / 附录 A / 附录 B：临时清理不能删除无扩展名点文件。
#[test]
fn temp_cleanup_keeps_extensionless_dotfiles_through_execution() {
    let f = Fixture::new();
    for (name, bytes) in [
        (".tmp", b"tmp".as_slice()),
        (".temp", b"temp".as_slice()),
        (".bak", b"bak".as_slice()),
    ] {
        f.write_now(name, bytes);
    }
    f.write_now("discard.tmp", b"temporary");
    let cfg = Config {
        clean_temp: true,
        ..Config::default()
    };
    let task = prepare_at(&f.root, cfg.clone(), Context::default(), &f.state).unwrap();
    assert_eq!(
        task.summary.planned_delete, 1,
        "只删除真正带 .tmp 扩展名的普通文件"
    );
    assert_eq!(task.summary.planned_move, 3, "三个点文件按无扩展名归其他");
    Fixture::apply(&task);
    for (name, bytes) in [
        (".tmp", b"tmp".as_slice()),
        (".temp", b"temp".as_slice()),
        (".bak", b"bak".as_slice()),
    ] {
        assert_eq!(fs::read(f.root.join("其他").join(name)).unwrap(), bytes);
    }
    assert!(!f.root.join("discard.tmp").exists());
    let again = prepare_at(&f.root, cfg, Context::default(), &f.state).unwrap();
    assert_eq!(again.summary.planned_delete, 0);
    assert_eq!(again.summary.planned_move, 0);
}

// C-20：不得截断扩展名；摘要与主体都放不下时保留原项并报告失败。
#[test]
fn conflict_with_extreme_extension_preserves_both_sources_and_other_moves() {
    let fixture = Fixture::new();
    let name = format!("x.{}", "z".repeat(247));
    let first = fixture.write_now(&format!("left/{name}"), b"left");
    let second = fixture.write_now(&format!("right/{name}"), b"right");
    fixture.write_now("independent.txt", b"moves");
    let task = fixture.plan_default();

    assert_eq!(task.summary.errors, 2);
    assert_eq!(task.summary.planned_move, 1);
    let db = jchtools_file_core::db::Database::open_existing(&task.directory).unwrap();
    let moves = db.actions_page_filtered(0, 10, Some("move")).unwrap();
    assert_eq!(moves.len(), 3);
    let independent = moves
        .iter()
        .find(|row| row.source == "independent.txt")
        .unwrap();
    assert!(independent.selected);
    assert_eq!(independent.state, "pending");
    for source in [format!("left/{name}"), format!("right/{name}")] {
        let row = moves.iter().find(|row| row.source == source).unwrap();
        assert!(!row.selected);
        assert_eq!(row.state, "failed");
        assert!(row.reason.contains("扩展名过长"));
    }
    let failed: i64 = db.conn.query_row(
        "SELECT count(*) FROM events WHERE phase='归类' AND result='失败' AND reason LIKE '%扩展名过长%'",
        [],
        |row| row.get(0),
    ).unwrap();
    assert_eq!(failed, 2);
    drop(db);

    Fixture::apply(&task);
    assert_eq!(fs::read(first).unwrap(), b"left");
    assert_eq!(fs::read(second).unwrap(), b"right");
    assert_eq!(fs::read(fixture.root.join("文档/independent.txt")).unwrap(), b"moves");
}

// 覆盖 C-18 / C-20：来源候选已经超限时，即使去来源后完整摘要名能放下仍须截到 25。
#[test]
fn oversized_source_candidate_keeps_forced_digest_truncation() {
    let f = Fixture::new();
    let first = "long_source_first/abcdefghijklmnopqrstuvwxyz.pdf";
    let second = "long_source_second/abcdefghijklmnopqrstuvwxyz.pdf";
    f.write_now(first, b"first");
    f.write_now(second, b"second");
    let task = f.plan_default();
    Fixture::apply(&task);
    for (source, contents) in [(first, b"first".as_slice()), (second, b"second".as_slice())] {
        let target = format!("文档/abcdefghijklmnopqrstuvwxy_{}.pdf", digest8(source));
        assert_eq!(fs::read(f.root.join(target)).unwrap(), contents);
        assert!(!f.root.join(source).exists());
    }
    let again = f.plan_default();
    assert_eq!(again.summary.planned_move, 0);
}

// 覆盖 H-01/H-05/S-04：同名用户目录照常整理，仅标记完整的本工具工作区受保护。
#[test]
fn ordinary_work_directory_is_processed_but_owned_workspace_is_preserved() {
    let f = Fixture::new();
    let owner = "12345678-1234-1234-1234-123456789abc";
    let workspace = format!(".jchtools-work/{owner}");
    let marker = format!("{workspace}/OWNER");
    let payload = format!("{workspace}/content/keep.txt");
    f.write_now(&marker, owner.as_bytes());
    f.write_now(&payload, b"workspace payload");
    fs::create_dir_all(f.root.join(&workspace).join("content/empty")).unwrap();
    f.write_now(".jchtools-work/user.txt", b"user payload");
    fs::create_dir_all(f.root.join(".jchtools-work/user-empty/chain")).unwrap();
    f.write_now("ordinary.txt", b"ordinary payload");
    let task = f.plan_default();
    assert_eq!(
        task.summary.scanned, 2,
        "只排除带有效所有权标记的工作区子树"
    );
    Fixture::apply(&task);
    assert_eq!(
        fs::read(f.root.join("文档/user.txt")).unwrap(),
        b"user payload"
    );
    assert_eq!(
        fs::read(f.root.join("文档/ordinary.txt")).unwrap(),
        b"ordinary payload"
    );
    assert!(!f.root.join(".jchtools-work/user-empty").exists());
    assert!(!f.root.join(".jchtools-work/user.txt").exists());
    assert_eq!(fs::read(f.root.join(marker)).unwrap(), owner.as_bytes());
    assert_eq!(
        fs::read(f.root.join(payload)).unwrap(),
        b"workspace payload"
    );
    assert!(f.root.join(&workspace).join("content/empty").is_dir());
    let again = f.plan_default();
    assert_eq!(again.summary.planned_move, 0);
    assert_eq!(again.summary.planned_delete, 0);
    assert_eq!(again.summary.planned_empty, 0);
    // 直接选择已标记工作区及其后代时，入口拒绝，不能绕过整树保护。
    let selected = f.root.join(&workspace);
    let tasks = jchtools_file_core::task::task_directories(&f.state).unwrap();
    let tasks_before = fs::read_dir(&tasks).unwrap().count();
    for root in [selected.clone(), selected.join("content/empty")] {
        assert!(prepare_at(&root, Config::default(), Context::default(), &f.state,).is_err());
    }
    assert_eq!(
        fs::read_dir(&tasks).unwrap().count(),
        tasks_before
    );
    assert_eq!(fs::read(selected.join("OWNER")).unwrap(), owner.as_bytes());
    assert_eq!(
        fs::read(selected.join("content/keep.txt")).unwrap(),
        b"workspace payload"
    );
    assert!(selected.join("content/empty").is_dir());
}

// 覆盖 S-04/H-05：避让同名占用生成的工作区同样保护，普通同名族目录仍参与整理。
#[test]
fn numbered_workspace_wrapper_protects_only_marked_children() {
    let f = Fixture::new();
    let owner = "12345678-1234-1234-1234-123456789abc";
    let workspace = format!(".jchtools-work (1)/{owner}");
    f.write_now(&format!("{workspace}/OWNER"), owner.as_bytes());
    f.write_now(
        &format!("{workspace}/content/keep.txt"),
        b"workspace payload",
    );
    fs::create_dir_all(f.root.join(&workspace).join("content/empty")).unwrap();
    f.write_now(".jchtools-work (2)/user.txt", b"user payload");
    fs::create_dir_all(f.root.join(".jchtools-work (2)/empty/chain")).unwrap();
    let task = f.plan_default();
    assert_eq!(task.summary.scanned, 1);
    Fixture::apply(&task);
    assert_eq!(
        fs::read(f.root.join("文档/user.txt")).unwrap(),
        b"user payload"
    );
    assert!(!f.root.join(".jchtools-work (2)").exists());
    let selected = f.root.join(&workspace);
    assert_eq!(fs::read(selected.join("OWNER")).unwrap(), owner.as_bytes());
    assert_eq!(
        fs::read(selected.join("content/keep.txt")).unwrap(),
        b"workspace payload"
    );
    assert!(selected.join("content/empty").is_dir());
    for root in [selected.clone(), selected.join("content/empty")] {
        assert!(prepare_at(&root, Config::default(), Context::default(), &f.state,).is_err());
    }
    let again = f.plan_default();
    assert_eq!(again.summary.planned_move, 0);
    assert_eq!(again.summary.planned_delete, 0);
    assert_eq!(again.summary.planned_empty, 0);
}
