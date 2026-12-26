//! Walking the syntax tree, with its code compiled once.
//!
//! `sqlparser` derives a walk over the whole tree that is generic in the
//! visitor. Each of our more than hundred visitors made a copy of all of it,
//! and compiling this crate took 13 GB of memory. The traits and functions here
//! have the names and the results of `sqlparser`'s, and walk with one type of
//! visitor that calls ours through a table. Clippy refuses the originals.

// The one place that uses the originals.
#![allow(clippy::disallowed_methods)]

use std::ops::ControlFlow;

use sqlparser::ast::{
    self, Expr, GroupByExpr, Ident, ObjectName, OrderBy, OrderByExpr, Query, Select, Statement,
    TableFactor, ValueWithSpan, Visitor, VisitorMut,
};

/// A visitor with what it broke off with, which the walk itself doesn't know.
struct Kept<'a, V, B> {
    visitor: &'a mut V,
    broke: Option<B>,
}

impl<V, B> Kept<'_, V, B> {
    fn keep(&mut self, flow: ControlFlow<B>) -> ControlFlow<()> {
        flow.map_break(|broke| self.broke = Some(broke))
    }
}

/// The only type of visitor that walks.
struct Any<'a>(&'a mut dyn Visitor<Break = ()>);

/// The only type of visitor that walks and changes the tree.
struct AnyMut<'a>(&'a mut dyn VisitorMut<Break = ()>);

/// Hands every call on, for a [`Kept`] and for the visitor that walks.
macro_rules! hand_on {
    ($visitor:ident $any:ident $($pre:ident $post:ident: $node:ty),* $(,)?) => {
        impl<V: $visitor> $visitor for Kept<'_, V, V::Break> {
            type Break = ();
            $(
                fn $pre(&mut self, node: $node) -> ControlFlow<()> {
                    let flow = self.visitor.$pre(node);
                    self.keep(flow)
                }
                fn $post(&mut self, node: $node) -> ControlFlow<()> {
                    let flow = self.visitor.$post(node);
                    self.keep(flow)
                }
            )*
        }

        impl $visitor for $any<'_> {
            type Break = ();
            $(
                fn $pre(&mut self, node: $node) -> ControlFlow<()> {
                    self.0.$pre(node)
                }
                fn $post(&mut self, node: $node) -> ControlFlow<()> {
                    self.0.$post(node)
                }
            )*
        }
    };
}

macro_rules! all_nodes {
    ($visitor:ident $any:ident [$($mutable:tt)*]) => {
        hand_on! { $visitor $any
            pre_visit_query post_visit_query: &$($mutable)* Query,
            pre_visit_select post_visit_select: &$($mutable)* Select,
            pre_visit_relation post_visit_relation: &$($mutable)* ObjectName,
            pre_visit_table_factor post_visit_table_factor: &$($mutable)* TableFactor,
            pre_visit_expr post_visit_expr: &$($mutable)* Expr,
            pre_visit_statement post_visit_statement: &$($mutable)* Statement,
            pre_visit_value post_visit_value: &$($mutable)* ValueWithSpan,
            pre_visit_ident post_visit_ident: &$($mutable)* Ident,
            pre_visit_order_by post_visit_order_by: &$($mutable)* OrderBy,
            pre_visit_order_by_expr post_visit_order_by_expr: &$($mutable)* OrderByExpr,
            pre_visit_group_by post_visit_group_by: &$($mutable)* GroupByExpr,
        }
    };
}

all_nodes!(Visitor Any []);
all_nodes!(VisitorMut AnyMut [mut]);

/// [`ast::Visit`].
pub(crate) trait Visit {
    /// Walks this node and all below it.
    fn visit<V: Visitor>(&self, visitor: &mut V) -> ControlFlow<V::Break>;
}

impl<T: ast::Visit> Visit for T {
    fn visit<V: Visitor>(&self, visitor: &mut V) -> ControlFlow<V::Break> {
        let mut kept = Kept {
            visitor,
            broke: None,
        };
        let _ = ast::Visit::visit(self, &mut Any(&mut kept));
        kept.broke
            .map_or(ControlFlow::Continue(()), ControlFlow::Break)
    }
}

/// [`ast::VisitMut`].
pub(crate) trait VisitMut {
    /// Walks this node and all below it.
    fn visit<V: VisitorMut>(&mut self, visitor: &mut V) -> ControlFlow<V::Break>;
}

impl<T: ast::VisitMut> VisitMut for T {
    fn visit<V: VisitorMut>(&mut self, visitor: &mut V) -> ControlFlow<V::Break> {
        let mut kept = Kept {
            visitor,
            broke: None,
        };
        let _ = ast::VisitMut::visit(self, &mut AnyMut(&mut kept));
        kept.broke
            .map_or(ControlFlow::Continue(()), ControlFlow::Break)
    }
}

/// A function for the nodes of one kind, which calls a closure for each.
macro_rules! each {
    ($($name:ident $name_mut:ident $each:ident $pre:ident $post:ident $node:ty;)*) => {
        $(
            struct $each<F>(F);

            impl<B, F: FnMut(&$node) -> ControlFlow<B>> Visitor for $each<F> {
                type Break = B;
                fn $pre(&mut self, node: &$node) -> ControlFlow<B> {
                    (self.0)(node)
                }
            }

            impl<B, F: FnMut(&mut $node) -> ControlFlow<B>> VisitorMut for $each<F> {
                type Break = B;
                fn $post(&mut self, node: &mut $node) -> ControlFlow<B> {
                    (self.0)(node)
                }
            }

            #[doc = concat!("[`ast::", stringify!($name), "`]: a node before those below it.")]
            pub(crate) fn $name<T: Visit, B>(
                tree: &T,
                each: impl FnMut(&$node) -> ControlFlow<B>,
            ) -> ControlFlow<B> {
                Visit::visit(tree, &mut $each(each))
            }

            #[doc = concat!("[`ast::", stringify!($name_mut), "`]: a node after those below it.")]
            pub(crate) fn $name_mut<T: VisitMut, B>(
                tree: &mut T,
                each: impl FnMut(&mut $node) -> ControlFlow<B>,
            ) -> ControlFlow<B> {
                VisitMut::visit(tree, &mut $each(each))
            }
        )*
    };
}

each! {
    visit_expressions visit_expressions_mut EachExpr pre_visit_expr post_visit_expr Expr;
    visit_relations visit_relations_mut EachRelation pre_visit_relation post_visit_relation ObjectName;
}
