//! Counts numeric `const` declarations in production code that lack a `///`
//! prose line explaining why they have that value, evaluated via `syn` AST.

use syn::visit::{self, Visit};
use syn::{
    Attribute, Expr, ImplItemConst, ItemConst, ItemFn, ItemImpl, ItemMod, Lit, Meta, Type, UnOp,
};

use super::shape::is_cfg_test;

const INT_TYPES: &[&str] = &[
    "u8", "u16", "u32", "u64", "u128", "usize", "i8", "i16", "i32", "i64", "i128", "isize",
];

/// Minimum alphabetic words on a `///` line to count as stating a reason.
const MIN_REASON_WORDS: usize = 3;

/// Minimum length of a word counted as prose in a constant's reason line.
const MIN_PROSE_WORD_LEN: usize = 2;

/// Counts integer constants in `source` whose value is fixed literally here and
/// that lack a `///` prose reason directly above them.
pub(super) fn numeric_consts_without_reason(source: &str) -> usize {
    let Ok(file) = syn::parse_file(source) else {
        return 0;
    };

    struct ConstVisitor {
        violations: usize,
    }

    impl<'ast> Visit<'ast> for ConstVisitor {
        fn visit_item_mod(&mut self, node: &'ast ItemMod) {
            if is_cfg_test(&node.attrs) {
                return;
            }
            visit::visit_item_mod(self, node);
        }

        fn visit_item_impl(&mut self, node: &'ast ItemImpl) {
            if is_cfg_test(&node.attrs) {
                return;
            }
            visit::visit_item_impl(self, node);
        }

        fn visit_item_fn(&mut self, node: &'ast ItemFn) {
            if is_cfg_test(&node.attrs) {
                return;
            }
            visit::visit_item_fn(self, node);
        }

        fn visit_item_const(&mut self, node: &'ast ItemConst) {
            if !is_cfg_test(&node.attrs)
                && is_int_type(&node.ty)
                && is_integer_literal_expr(&node.expr)
                && !states_a_reason(&node.attrs)
            {
                self.violations += 1;
            }
            visit::visit_item_const(self, node);
        }

        fn visit_impl_item_const(&mut self, node: &'ast ImplItemConst) {
            if !is_cfg_test(&node.attrs)
                && is_int_type(&node.ty)
                && is_integer_literal_expr(&node.expr)
                && !states_a_reason(&node.attrs)
            {
                self.violations += 1;
            }
            visit::visit_impl_item_const(self, node);
        }
    }

    let mut visitor = ConstVisitor { violations: 0 };
    visitor.visit_file(&file);
    visitor.violations
}

fn is_int_type(ty: &Type) -> bool {
    let Type::Path(tp) = ty else {
        return false;
    };
    tp.qself.is_none()
        && tp.path.segments.len() == 1
        && tp
            .path
            .segments
            .first()
            .is_some_and(|seg| INT_TYPES.contains(&seg.ident.to_string().as_str()))
}

fn is_integer_literal_expr(expr: &Expr) -> bool {
    match expr {
        Expr::Lit(lit) => matches!(lit.lit, Lit::Int(_)),
        Expr::Unary(u) if matches!(u.op, UnOp::Neg(_)) => is_integer_literal_expr(&u.expr),
        Expr::Binary(b) => is_integer_literal_expr(&b.left) && is_integer_literal_expr(&b.right),
        Expr::Paren(p) => is_integer_literal_expr(&p.expr),
        Expr::Group(g) => is_integer_literal_expr(&g.expr),
        _ => false,
    }
}

fn states_a_reason(attrs: &[Attribute]) -> bool {
    attrs.iter().any(|attr| {
        if !attr.path().is_ident("doc") {
            return false;
        }
        let Meta::NameValue(ref nv) = attr.meta else {
            return false;
        };
        let Expr::Lit(ref lit) = nv.value else {
            return false;
        };
        let Lit::Str(ref doc_line) = lit.lit else {
            return false;
        };
        doc_line.value().lines().any(|line| {
            line.split_whitespace()
                .map(|word| word.trim_matches(|c: char| !c.is_alphanumeric()))
                .filter(|word| {
                    word.len() >= MIN_PROSE_WORD_LEN && word.chars().all(char::is_alphabetic)
                })
                .count()
                >= MIN_REASON_WORDS
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn planted_numeric_const_without_reason_fails_until_documented() {
        assert_eq!(
            numeric_consts_without_reason("const LIMIT: usize = 10;\n"),
            1
        );
        assert_eq!(
            numeric_consts_without_reason("const MASK: u32 = 0o600;\n"),
            1
        );
        assert_eq!(
            numeric_consts_without_reason(
                "/// Maximum idle timeout in seconds.\nconst LIMIT: usize = 10;\n"
            ),
            0
        );
    }
}
