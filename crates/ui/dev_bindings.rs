use i_slint_compiler::{
    diagnostics::BuildDiagnostics,
    literals::unescape_string,
    names::to_pascal_case,
    parser::{identifier_text, parse_file, syntax_nodes as ast, SyntaxKind, SyntaxNode},
};
use std::{
    collections::{BTreeMap, BTreeSet},
    fmt::Write,
    path::{Path, PathBuf},
};

pub(crate) fn generate(ui: &Path) -> String {
    let exports = exports(&ui.join("app.slint"), &mut BTreeMap::new());
    let mut rust = String::new();
    let mut inputs = String::new();
    let mut emitted = BTreeSet::new();
    for (alias, item) in exports {
        let name = item.name();
        if emitted.insert(name.clone()) {
            match &item {
                Item::Enum(node) => enumeration(&mut rust, &name, node),
                Item::Struct(node) => structure(&mut rust, &name, node),
                Item::Component(node) if alias == "AppWindow" => {
                    interface(&mut rust, &mut inputs, "", "AppWindow", "self", node);
                }
                Item::Component(node) if keyword(node, "global") => {
                    global(&mut rust, &mut inputs, &name, &alias, node);
                }
                Item::Component(_) => panic!("开发绑定不支持导出的窗口：{alias}"),
            }
        }
        if alias != name {
            emit(
                &mut rust,
                format_args!("pub use self::{} as {};\n", ident(&name), ident(&alias)),
            );
        }
    }
    emit(
        &mut rust,
        format_args!("pub(crate) const LIVE_INPUTS: &[(&str, &str)] = &[\n{inputs}];\n"),
    );
    rust
}

pub(crate) fn generate_background(file: &Path) -> String {
    let exports = exports(file, &mut BTreeMap::new());
    let mut rust = String::new();
    for (ty, prefix) in [
        ("ResultWindow", "RESULT"),
        ("ProgressWindow", "PROGRESS"),
        ("SettingsWindow", "SETTINGS"),
        ("UpdatePromptWindow", "UPDATE_PROMPT"),
    ] {
        let Some(Item::Component(node)) = exports.get(ty) else {
            panic!("截图界面缺少导出的 Slint 窗口：{ty}");
        };
        let mut inputs = String::new();
        interface(&mut rust, &mut inputs, "", ty, "self", node);
        emit(
            &mut rust,
            format_args!("pub(crate) const {prefix}_INPUTS: &[(&str, &str)] = &[\n{inputs}];\n"),
        );
    }
    rust
}

#[derive(Clone)]
enum Item {
    Enum(ast::EnumDeclaration),
    Struct(ast::StructDeclaration),
    Component(ast::Component),
}

impl Item {
    fn name(&self) -> String {
        let identifier = match self {
            Self::Enum(node) => node.DeclaredIdentifier(),
            Self::Struct(node) => node.DeclaredIdentifier(),
            Self::Component(node) => node.DeclaredIdentifier(),
        };
        name(&identifier)
    }
}

type Exports = BTreeMap<String, Item>;

fn exports(path: &Path, files: &mut BTreeMap<PathBuf, Exports>) -> Exports {
    let path = path
        .canonicalize()
        .unwrap_or_else(|error| panic!("无法定位 Slint 接口 {}：{error}", path.display()));
    if let Some(items) = files.get(&path) {
        return items.clone();
    }
    // 只让公共接口文件参与 Rust 生成，不读取普通组件的导入树。
    println!("cargo:rerun-if-changed={}", path.display());
    let mut diagnostics = BuildDiagnostics::default();
    let document = parse_file(&path, &mut diagnostics).and_then(ast::Document::new);
    assert!(
        !diagnostics.has_errors(),
        "Slint 接口解析失败 {}：\n{}",
        path.display(),
        diagnostics.to_string_vec().join("\n")
    );
    let Some(document) = document else {
        panic!("无法读取 Slint 接口：{}", path.display())
    };
    let mut local = Exports::new();
    let mut items = Exports::new();
    for item in document
        .EnumDeclaration()
        .map(Item::Enum)
        .chain(document.StructDeclaration().map(Item::Struct))
        .chain(document.Component().map(Item::Component))
    {
        local.insert(item.name(), item);
    }
    for list in document.ExportsList() {
        for item in list
            .EnumDeclaration()
            .map(Item::Enum)
            .chain(list.StructDeclaration().map(Item::Struct))
            .chain(list.Component().map(Item::Component))
        {
            local.insert(item.name(), item.clone());
            items.insert(item.name(), item);
        }
    }
    for list in document.ExportsList() {
        let source = list.ExportModule().map(|module| {
            let literal = module
                .child_text(SyntaxKind::StringLiteral)
                .and_then(|text| unescape_string(&text));
            let Some(literal) = literal else {
                panic!("无效的 Slint 转导出路径：{}", path.display())
            };
            exports(&path.with_file_name(literal.as_str()), files)
        });
        if list.ExportSpecifier().next().is_none() {
            if let Some(source) = source {
                items.extend(source);
            }
            continue;
        }
        for specifier in list.ExportSpecifier() {
            let original = name(&specifier.ExportIdentifier());
            let alias = specifier
                .ExportName()
                .map_or_else(|| original.clone(), |node| name(&node));
            let Some(item) = source.as_ref().unwrap_or(&local).get(&original) else {
                panic!("找不到 Slint 导出项 {original}：{}", path.display());
            };
            items.insert(alias, item.clone());
        }
    }
    files.insert(path, items.clone());
    items
}

fn name(node: &SyntaxNode) -> String {
    identifier_text(node)
        .unwrap_or_else(|| panic!("Slint 接口缺少标识符：{}", node.text()))
        .to_string()
}

fn keyword(node: &SyntaxNode, expected: &str) -> bool {
    node.children_with_tokens()
        .filter_map(|part| part.into_token())
        .any(|token| token.kind() == SyntaxKind::Identifier && token.text() == expected)
}

fn ident(name: &str) -> String {
    match name {
        "self" | "Self" | "super" | "crate" => format!("{name}_"),
        _ => format!("r#{}", name.replace('-', "_")),
    }
}

fn rust_type(node: &ast::Type) -> String {
    if let Some(array) = node.ArrayType() {
        return format!("slint::ModelRc<{}>", rust_type(&array.Type()));
    }
    let Some(qualified) = node.QualifiedName() else {
        panic!("开发绑定不支持此 Slint 类型：{}", node.text())
    };
    assert!(
        qualified.child_text(SyntaxKind::Dot).is_none(),
        "开发绑定不支持限定类型：{}",
        qualified.text()
    );
    let ty = name(&qualified);
    match ty.as_str() {
        "bool" => "bool",
        "int" => "i32",
        "float" | "angle" | "length" | "physical-length" | "percent" | "rem" => "f32",
        "duration" => "i64",
        "string" => "slint::SharedString",
        "brush" => "slint::Brush",
        "image" => "slint::Image",
        "keys" => "slint::Keys",
        _ => return ident(&ty),
    }
    .to_owned()
}

fn emit(out: &mut String, args: std::fmt::Arguments<'_>) {
    assert!(out.write_fmt(args).is_ok(), "无法生成 Slint 开发绑定");
}

fn enumeration(out: &mut String, name: &str, node: &ast::EnumDeclaration) {
    let ty = ident(name);
    let variants: Vec<_> = node
        .EnumValue()
        .map(|node| {
            let slint = self::name(&node);
            (ident(&to_pascal_case(&slint)), slint)
        })
        .collect();
    emit(
        out,
        format_args!("#[derive(Default, Copy, Clone, PartialEq, Debug)]\npub enum {ty} {{\n"),
    );
    for (index, (variant, _)) in variants.iter().enumerate() {
        if index == 0 {
            out.push_str("#[default]\n");
        }
        emit(out, format_args!("{variant},\n"));
    }
    emit(out, format_args!("}}\nimpl From<{ty}> for slint_interpreter::Value {{\nfn from(value: {ty}) -> Self {{\nlet variant = match value {{\n"));
    for (variant, slint) in &variants {
        emit(out, format_args!("{ty}::{variant} => {slint:?},\n"));
    }
    emit(out, format_args!("}};\nSelf::EnumerationValue({name:?}.into(), variant.into())\n}}\n}}\nimpl TryFrom<slint_interpreter::Value> for {ty} {{\ntype Error = slint_interpreter::Value;\nfn try_from(value: slint_interpreter::Value) -> Result<Self, Self::Error> {{\nmatch &value {{\nslint_interpreter::Value::EnumerationValue(ty, variant) if ty == {name:?} => match variant.as_str() {{\n"));
    for (variant, slint) in &variants {
        emit(out, format_args!("{slint:?} => Ok(Self::{variant}),\n"));
    }
    out.push_str("_ => Err(value),\n},\n_ => Err(value),\n}\n}\n}\n");
}

fn structure(out: &mut String, name: &str, node: &ast::StructDeclaration) {
    let ty = ident(name);
    let fields: Vec<_> = node
        .ObjectType()
        .ObjectTypeMember()
        .map(|field| {
            let slint = self::name(&field);
            assert!(
                field.Expression().is_none(),
                "开发绑定不支持自定义字段默认值：{name}.{slint}"
            );
            (ident(&slint), slint, rust_type(&field.Type()))
        })
        .collect();
    emit(
        out,
        format_args!("#[derive(Default, Clone, Debug, PartialEq)]\npub struct {ty} {{\n"),
    );
    for (field, _, field_ty) in &fields {
        emit(out, format_args!("pub {field}: {field_ty},\n"));
    }
    emit(out, format_args!("}}\nimpl From<{ty}> for slint_interpreter::Value {{\nfn from(value: {ty}) -> Self {{\nSelf::Struct([\n"));
    for (field, slint, _) in &fields {
        emit(
            out,
            format_args!("({slint:?}.into(), value.{field}.into()),\n"),
        );
    }
    emit(out, format_args!("].into_iter().collect())\n}}\n}}\nimpl TryFrom<slint_interpreter::Value> for {ty} {{\ntype Error = slint_interpreter::Value;\nfn try_from(value: slint_interpreter::Value) -> Result<Self, Self::Error> {{\nlet slint_interpreter::Value::Struct(fields) = &value else {{ return Err(value); }};\n(|| Some(Self {{\n"));
    for (field, slint, _) in &fields {
        emit(
            out,
            format_args!("{field}: fields.get_field({slint:?})?.clone().try_into().ok()?,\n"),
        );
    }
    out.push_str("}))().ok_or(value)\n}\n}\n");
}

fn global(
    out: &mut String,
    inputs: &mut String,
    name: &str,
    exported: &str,
    node: &ast::Component,
) {
    let ty = ident(name);
    emit(
        out,
        format_args!(
            r"
pub struct {ty}<'a>(AppWindow, std::marker::PhantomData<&'a AppWindow>);
impl<'a> slint::Global<'a, AppWindow> for {ty}<'a> {{
    type StaticSelf = {ty}<'static>;

    fn get(component: &'a AppWindow) -> Self {{
        Self(slint::ComponentHandle::clone_strong(component), std::marker::PhantomData)
    }}

    fn as_weak(&self) -> slint::Weak<Self::StaticSelf> {{
        slint::Weak::new(slint::ComponentHandle::as_weak(&self.0))
    }}
}}
impl slint::StrongHandle for {ty}<'static> {{
    type WeakInner = slint::Weak<AppWindow>;

    fn upgrade_from_weak_inner(inner: &Self::WeakInner) -> Option<Self> {{
        Some(Self(inner.upgrade()?, std::marker::PhantomData))
    }}
}}
"
        ),
    );
    interface(out, inputs, exported, &format!("{ty}<'_>"), "self.0", node);
}

fn interface(
    out: &mut String,
    inputs: &mut String,
    global: &str,
    ty: &str,
    handle: &str,
    node: &ast::Component,
) {
    emit(out, format_args!("impl {ty} {{\n"));
    let element = node.Element();
    for property in element.PropertyDeclaration() {
        let writable = keyword(&property, "in")
            || keyword(&property, "in-out")
            || keyword(&property, "in_out");
        if !writable && !keyword(&property, "out") {
            continue;
        }
        let name = name(&property.DeclaredIdentifier());
        let method = name.replace('-', "_");
        let ty = rust_type(
            &property
                .Type()
                .unwrap_or_else(|| panic!("公开 Slint 属性缺少显式类型：{name}")),
        );
        let error = format!("Slint 属性类型不匹配：{global}.{name}");
        emit(out, format_args!("pub fn get_{method}(&self) -> {ty} {{\n{handle}.read({global:?}, {name:?}).try_into().unwrap_or_else(|_| panic!(\"{{}}\", {error:?}))\n}}\n"));
        if writable {
            emit(out, format_args!("pub fn set_{method}(&self, value: {ty}) {{\n{handle}.write({global:?}, {name:?}, value.into());\n}}\n"));
            emit(inputs, format_args!("({global:?}, {name:?}),\n"));
        }
    }
    let mut members = Members {
        out,
        global,
        handle,
    };
    for callback in element.CallbackDeclaration() {
        let name = name(&callback.DeclaredIdentifier());
        let args: Vec<_> = callback
            .CallbackDeclarationParameter()
            .map(|arg| rust_type(&arg.Type()))
            .collect();
        members.callable(
            &name,
            &args,
            callback
                .ReturnType()
                .map(|ty| rust_type(&ty.Type()))
                .as_deref(),
            true,
        );
    }
    for function in element.Function().filter(|node| keyword(node, "public")) {
        let name = name(&function.DeclaredIdentifier());
        let args: Vec<_> = function
            .ArgumentDeclaration()
            .map(|arg| rust_type(&arg.Type()))
            .collect();
        members.callable(
            &name,
            &args,
            function
                .ReturnType()
                .map(|ty| rust_type(&ty.Type()))
                .as_deref(),
            false,
        );
    }
    out.push_str("}\n");
}

struct Members<'a> {
    out: &'a mut String,
    global: &'a str,
    handle: &'a str,
}

impl Members<'_> {
    fn callable(&mut self, name: &str, args: &[String], ret: Option<&str>, callback: bool) {
        let Self {
            out,
            global,
            handle,
        } = self;
        let method = name.replace('-', "_");
        let return_type = ret.map_or_else(String::new, |ty| format!(" -> {ty}"));
        emit(out, format_args!("pub fn invoke_{method}(&self"));
        for (index, ty) in args.iter().enumerate() {
            emit(out, format_args!(", arg_{index}: {ty}"));
        }
        emit(out, format_args!("){return_type} {{\n"));
        if ret.is_none() {
            out.push_str("let _ = ");
        }
        emit(out, format_args!("{handle}.call({global:?}, {name:?}, &["));
        for index in 0..args.len() {
            emit(out, format_args!("arg_{index}.into(),"));
        }
        out.push_str("])");
        if ret.is_some() {
            let error = format!("Slint 调用返回值类型不匹配：{global}.{name}");
            emit(
                out,
                format_args!(".try_into().unwrap_or_else(|_| panic!(\"{{}}\", {error:?}))\n"),
            );
        } else {
            out.push_str(";\n");
        }
        out.push_str("}\n");
        if !callback {
            return;
        }
        let closure_arg = if args.is_empty() { "_" } else { "args" };
        emit(out, format_args!("pub fn on_{method}(&self, f: impl FnMut({}){return_type} + 'static) {{\nlet f = std::cell::RefCell::new(f);\n{handle}.bind({global:?}, {name:?}, move |{closure_arg}| {{\n", args.join(", ")));
        for index in 0..args.len() {
            let error = format!("Slint 回调参数 {index} 类型不匹配：{global}.{name}");
            emit(out, format_args!("let arg_{index} = args[{index}].clone().try_into().unwrap_or_else(|_| panic!(\"{{}}\", {error:?}));\n"));
        }
        out.push_str("(f.borrow_mut())(");
        for index in 0..args.len() {
            emit(out, format_args!("arg_{index},"));
        }
        if ret.is_some() {
            out.push_str(").into()\n");
        } else {
            out.push_str(");\nslint_interpreter::Value::Void\n");
        }
        out.push_str("});\n}\n");
    }
}
