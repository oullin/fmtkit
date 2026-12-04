//! `quality/no-reflect-get`: no `Reflect.get`; use typed property access or parse dynamic input into a domain type.

use oxc_ast::{AstKind, AstType};
use oxc_semantic::AstNode;

use super::super::anti_slop::shared::is_global_member;
use super::super::{Context, Rule};

pub const NAME: &str = "quality/no-reflect-get";

pub struct NoReflectGet;

impl Rule for NoReflectGet {
    fn name(&self) -> &'static str {
        NAME
    }

    fn handles(&self) -> Option<&'static [AstType]> {
        Some(&[AstType::CallExpression])
    }

    fn run<'a>(&self, node: &AstNode<'a>, ctx: &mut Context<'_, 'a>) {
        if let AstKind::CallExpression(call) = node.kind()
            && is_global_member(ctx, &call.callee, "Reflect", "get")
        {
            ctx.report(call.span, "Replace `Reflect.get` with typed property access. Parse dynamic input into a named domain type before reading it.");
        }
    }
}
