//! Item-level test exclusions and structural field references. A field access
//! is evidence of use, not proof that the receiver has a particular type.
use std::collections::BTreeSet;
use std::path::Path;

use syn::spanned::Spanned;
use syn::visit::{self, Visit};
use syn::{Attribute, Item, Member};

#[derive(Default)]
pub(super) struct Scan {
    pub lines: usize,
    pub declared: Vec<(String, String)>,
    pub read: BTreeSet<String>,
}
pub(super) fn scan(path: &Path) -> Result<Scan, String> {
    std::fs::read_to_string(path)
        .map_err(|e| e.to_string())
        .and_then(|text| parse(&text).map_err(|e| e.to_string()))
        .map_err(|e| format!("{}: {e}", path.display()))
}
fn parse(text: &str) -> syn::Result<Scan> {
    let file = syn::parse_file(text)?;
    let mut result = Scan {
        lines: text.lines().count(),
        ..Default::default()
    };
    result.visit_file(&file);
    Ok(result)
}
fn tests(attrs: &[Attribute]) -> bool {
    attrs.iter().any(|attr| {
        attr.path()
            .segments
            .last()
            .is_some_and(|segment| segment.ident == "test")
            || (attr.path().is_ident("cfg") && attr.parse_args::<syn::Ident>().is_ok_and(|id| id == "test"))
    })
}
impl Scan {
    fn skip(&mut self, span: proc_macro2::Span) {
        self.lines = self.lines.saturating_sub(span.end().line - span.start().line + 1);
    }
    fn field(&mut self, member: &Member) {
        if let Member::Named(name) = member {
            self.read.insert(name.to_string());
        }
    }
}
impl<'ast> Visit<'ast> for Scan {
    fn visit_item(&mut self, item: &'ast Item) {
        let attrs = match item {
            Item::Const(i) => &i.attrs,
            Item::Enum(i) => &i.attrs,
            Item::ExternCrate(i) => &i.attrs,
            Item::Fn(i) => &i.attrs,
            Item::ForeignMod(i) => &i.attrs,
            Item::Impl(i) => &i.attrs,
            Item::Macro(i) => &i.attrs,
            Item::Mod(i) => &i.attrs,
            Item::Static(i) => &i.attrs,
            Item::Struct(i) => &i.attrs,
            Item::Trait(i) => &i.attrs,
            Item::TraitAlias(i) => &i.attrs,
            Item::Type(i) => &i.attrs,
            Item::Union(i) => &i.attrs,
            Item::Use(i) => &i.attrs,

            _ => return,
        };
        if tests(attrs) {
            self.skip(item.span());
            return;
        }
        if let Item::Struct(s) = item
            && matches!(s.vis, syn::Visibility::Public(_))
        {
            for field in &s.fields {
                if matches!(field.vis, syn::Visibility::Public(_))
                    && !tests(&field.attrs)
                    && let Some(name) = &field.ident
                {
                    self.declared.push((s.ident.to_string(), name.to_string()));
                }
            }
        }
        visit::visit_item(self, item);
    }
    fn visit_impl_item_fn(&mut self, item: &'ast syn::ImplItemFn) {
        if tests(&item.attrs) {
            self.skip(item.span());
        } else {
            visit::visit_impl_item_fn(self, item);
        }
    }
    fn visit_expr_field(&mut self, expr: &'ast syn::ExprField) {
        self.field(&expr.member);
        visit::visit_expr_field(self, expr);
    }
    fn visit_field_pat(&mut self, pat: &'ast syn::FieldPat) {
        self.field(&pat.member);
        visit::visit_field_pat(self, pat);
    }
}
#[test]
fn test_imports_do_not_hide_following_production_items() {
    let scan=parse("#[cfg(test)]\nuse fixture::X;\npub struct Global { pub log: bool }\n#[test]\nfn check(){ x.log; }\nfn real(){x.level;}").unwrap();
    assert_eq!(scan.lines, 2);
    assert_eq!(scan.declared, [("Global".into(), "log".into())]);
    assert_eq!(scan.read, BTreeSet::from(["level".into()]));
}
