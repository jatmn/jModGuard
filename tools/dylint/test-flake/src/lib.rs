#![feature(rustc_private)]

dylint_linting::dylint_library!();

extern crate rustc_errors;
extern crate rustc_hir;
extern crate rustc_lint;
extern crate rustc_middle;
extern crate rustc_session;
extern crate rustc_span;

use std::collections::{HashMap, HashSet};

use rustc_errors::{Diag, DiagCtxtHandle, Diagnostic};
use rustc_hir::def::Res;
use rustc_hir::def_id::{DefId, LocalDefId, LocalModId};
use rustc_hir::intravisit::FnKind;
use rustc_hir::{
    Body, Expr, ExprKind, FnDecl, ItemKind, MatchSource, Node, PatKind, QPath, StmtKind, UnOp,
    find_attr,
};
use rustc_lint::{LateContext, LateLintPass, LintContext};
use rustc_middle::ty;
use rustc_span::{Span, Symbol, sym};

#[unsafe(no_mangle)]
pub fn register_lints(sess: &rustc_session::Session, lint_store: &mut rustc_lint::LintStore) {
    dylint_linting::init_config(sess);
    lint_store.register_lints(&[TEST_FLAKE, SCALAR_CLIP, UNTYPED_WEB_JSON]);
    lint_store.register_late_lint_pass(Box::new(|_| Box::new(TestFlake::default())));
    lint_store.register_late_lint_pass(Box::new(|_| Box::new(ScalarClip)));
    lint_store.register_late_lint_pass(Box::new(|_| Box::new(UntypedWebJson::default())));
}

dylint_linting::declare_lint! {
    pub TEST_FLAKE,
    Warn,
    "real clocks, fixed waits and assertion retries in tests"
}

dylint_linting::declare_lint! {
    pub SCALAR_CLIP,
    Warn,
    "clipping text with Chars::take instead of jmodguard::scalars::clip"
}

dylint_linting::declare_lint! {
    pub UNTYPED_WEB_JSON,
    Warn,
    "returning untyped axum::Json<serde_json::Value> instead of a typed Serialize response struct"
}

dylint_linting::impl_lint_pass!(TestFlake => [TEST_FLAKE]);
dylint_linting::declare_lint_pass!(ScalarClip => [SCALAR_CLIP]);
dylint_linting::impl_lint_pass!(UntypedWebJson => [UNTYPED_WEB_JSON]);

#[derive(Default)]
pub struct TestFlake {
    tests: HashMap<LocalModId, HashMap<Symbol, bool>>,
}

#[derive(Default)]
pub struct UntypedWebJson {
    flagged_fns: HashSet<LocalDefId>,
}

impl<'tcx> LateLintPass<'tcx> for ScalarClip {
    fn check_expr(&mut self, cx: &LateContext<'tcx>, expr: &'tcx Expr<'tcx>) {
        if expr.span.in_external_macro(cx.tcx.sess.source_map()) {
            return;
        }
        let (def_id, receiver_ty) = match expr.kind {
            ExprKind::MethodCall(_, receiver, _, _) => {
                let Some(def_id) = cx.typeck_results().type_dependent_def_id(expr.hir_id) else {
                    return;
                };
                (def_id, cx.typeck_results().expr_ty_adjusted(receiver))
            }
            ExprKind::Path(qpath) => {
                if matches!(qpath, QPath::Resolved(_, path) if matches!(path.res, Res::Local(_))) {
                    return;
                }
                let ty::FnDef(def_id, args) = *cx.typeck_results().expr_ty(expr).kind() else {
                    return;
                };
                let Some(self_ty) = args.skip_binder().types().next() else {
                    return;
                };
                (def_id, self_ty)
            }
            _ => return,
        };
        if def_id.is_local() || cx.tcx.item_name(def_id).as_str() != "take" {
            return;
        }
        let path = ty::print::with_no_trimmed_paths!(cx.tcx.def_path_str(def_id));
        if path != "core::iter::traits::iterator::Iterator::take"
            && path != "std::iter::Iterator::take"
        {
            return;
        }
        if !is_chars_iter(cx, receiver_ty) {
            return;
        }
        cx.emit_span_lint(
            SCALAR_CLIP,
            expr.span.source_callsite(),
            FlakeDiagnostic(
                "clip text with jmodguard::scalars::clip; do not build a prefix with Chars::take"
                    .to_owned(),
            ),
        );
    }
}

fn is_chars_iter<'tcx>(cx: &LateContext<'tcx>, mut ty: ty::Ty<'tcx>) -> bool {
    loop {
        ty = ty.peel_refs();
        if let Some(boxed) = ty.boxed_ty() {
            ty = boxed;
            continue;
        }
        let ty::Adt(adt_def, args) = ty.kind() else {
            return false;
        };
        let path = ty::print::with_no_trimmed_paths!(cx.tcx.def_path_str(adt_def.did()));
        match path.as_str() {
            "core::str::iter::Chars" | "std::str::Chars" => return true,
            // Prefix-preserving standard iterator adapters still yield the same
            // leading Unicode scalar sequence as `Chars`.
            "core::iter::adapters::peekable::Peekable"
            | "core::iter::adapters::fuse::Fuse"
            | "core::iter::adapters::enumerate::Enumerate"
            | "core::iter::adapters::inspect::Inspect"
            | "std::iter::Peekable"
            | "std::iter::Fuse"
            | "std::iter::Enumerate"
            | "std::iter::Inspect" => {
                let Some(inner) = args.types().next() else {
                    return false;
                };
                ty = inner;
            }
            _ => return false,
        }
    }
}

impl<'tcx> LateLintPass<'tcx> for TestFlake {
    fn check_expr(&mut self, cx: &LateContext<'tcx>, expr: &'tcx Expr<'tcx>) {
        let Some(def_id) = function(cx, expr) else {
            return;
        };
        if def_id.is_local()
            || !matches!(
                cx.tcx.item_name(def_id).as_str(),
                "now" | "sleep" | "catch_unwind"
            )
        {
            return;
        }
        let path = ty::print::with_no_trimmed_paths!(cx.tcx.def_path_str(def_id));
        let (kind, help) = match path.as_str() {
            "std::thread::sleep" | "tokio::time::sleep" => {
                ("sleep", "wait on a signal or use paused Tokio time")
            }
            "std::time::SystemTime::now"
            | "std::time::Instant::now"
            | "tokio::time::Instant::now"
            | "chrono::Utc::now" => ("clock", "use an injected or paused clock"),
            "std::panic::catch_unwind" => ("retry", "let the first failed assertion fail the test"),
            _ => return,
        };

        // rustc expands both test attributes into a harness entry with a test marker.
        // Index those entries per module, then associate expressions with their test body.
        let module = cx.tcx.parent_module(expr.hir_id);
        let tests = self.tests.entry(module).or_insert_with(|| {
            cx.tcx
                .hir_module_free_items(module)
                .filter_map(|id| {
                    let item = cx.tcx.hir_item(id);
                    if !find_attr!(cx.tcx, item.hir_id(), RustcTestMarker(..)) {
                        return None;
                    }
                    match item.kind {
                        ItemKind::Const(ident, ..) | ItemKind::Static(_, ident, ..) => {
                            Some((ident.name, starts_paused(cx, item.span)))
                        }
                        _ => None,
                    }
                })
                .collect()
        });
        if tests.is_empty() {
            return;
        }
        let Some((test, starts_paused)) =
            cx.tcx.hir_parent_iter(expr.hir_id).find_map(|(_, node)| {
                if let Node::Item(item) = node
                    && let ItemKind::Fn { ident, .. } = item.kind
                    && let Some(&starts_paused) = tests.get(&ident.name)
                {
                    return Some((item, starts_paused));
                }
                None
            })
        else {
            return;
        };

        if path.starts_with("tokio::") && paused(cx, expr, starts_paused) {
            return;
        }
        if kind == "retry" && !masks_panic_in_loop(cx, expr) {
            return;
        }

        let qualified = cx.tcx.def_path_str(test.owner_id.def_id);
        cx.emit_span_lint(
            TEST_FLAKE,
            expr.span.source_callsite(),
            FlakeDiagnostic(format!("{kind} in test {qualified}: {help} ({path})")),
        );
    }
}

struct FlakeDiagnostic(String);

impl<'a> Diagnostic<'a, ()> for FlakeDiagnostic {
    fn into_diag(self, dcx: DiagCtxtHandle<'a>, level: rustc_errors::Level) -> Diag<'a, ()> {
        Diag::new(dcx, level, self.0)
    }
}

fn function(cx: &LateContext<'_>, expr: &Expr<'_>) -> Option<DefId> {
    if !matches!(expr.kind, ExprKind::Path(_)) {
        return None;
    }
    match *cx.typeck_results().expr_ty(expr).kind() {
        ty::FnDef(id, _) => Some(id),
        _ => None,
    }
}

fn masks_panic_in_loop(cx: &LateContext<'_>, callee: &Expr<'_>) -> bool {
    if !cx.tcx.hir_parent_iter(callee.hir_id).any(|(_, node)| {
        matches!(
            node,
            Node::Expr(Expr {
                kind: ExprKind::Loop(..),
                ..
            })
        )
    }) {
        return false;
    }
    let Node::Expr(call) = cx.tcx.parent_hir_node(callee.hir_id) else {
        return true;
    };
    let ExprKind::Call(function, _) = call.kind else {
        return true;
    };
    function.hir_id != callee.hir_id || !checks_caught_result(cx, call)
}

fn checks_caught_result(cx: &LateContext<'_>, value: &Expr<'_>) -> bool {
    match cx.tcx.parent_hir_node(value.hir_id) {
        Node::Expr(_) => checks_result_use(cx, value),
        Node::LetStmt(binding) if binding.init.is_some_and(|init| init.hir_id == value.hir_id) => {
            let PatKind::Binding(_, local, _, None) = binding.pat.kind else {
                return false;
            };
            let Node::Stmt(statement) = cx.tcx.parent_hir_node(binding.hir_id) else {
                return false;
            };
            let Node::Block(block) = cx.tcx.parent_hir_node(statement.hir_id) else {
                return false;
            };
            let mut statements = block
                .stmts
                .iter()
                .skip_while(|stmt| stmt.hir_id != statement.hir_id);
            statements.next();
            let next = match statements.next().map(|stmt| stmt.kind) {
                Some(StmtKind::Expr(next) | StmtKind::Semi(next)) => Some(next),
                None => block.expr,
                _ => None,
            };
            let Some(next) = next else {
                return false;
            };
            // Only follow the resolved binding when the next expression
            // checks or propagates it directly.
            let use_expr = assertion_condition(cx, next).unwrap_or(next);
            let operand = match use_expr.kind {
                ExprKind::MethodCall(_, receiver, _, _) | ExprKind::Ret(Some(receiver)) => receiver,
                ExprKind::Match(branch, _, MatchSource::TryDesugar(_))
                    if let ExprKind::Call(_, [argument]) = branch.kind =>
                {
                    argument
                }
                _ => return false,
            };
            matches!(operand.kind, ExprKind::Path(QPath::Resolved(_, path))
                if path.res == Res::Local(local))
                && checks_result_use(cx, operand)
        }
        _ => false,
    }
}

fn checks_result_use(cx: &LateContext<'_>, value: &Expr<'_>) -> bool {
    let Node::Expr(parent) = cx.tcx.parent_hir_node(value.hir_id) else {
        return false;
    };
    match parent.kind {
        ExprKind::MethodCall(method, receiver, args, _) if receiver.hir_id == value.hir_id => {
            match method.ident.name.as_str() {
                "unwrap" | "expect" | "unwrap_err" | "expect_err" => true,
                "unwrap_or_else" => matches!(
                    args,
                    [Expr { kind: ExprKind::Closure(handler), .. }]
                        if resumes_unwind(cx, cx.tcx.hir_body(handler.body).value)
                ),
                "is_ok" | "is_err" => cx
                    .tcx
                    .hir_parent_iter(parent.hir_id)
                    .map_while(|(_, node)| match node {
                        Node::Expr(expr) => Some(expr),
                        _ => None,
                    })
                    .find(|expr| {
                        !matches!(
                            expr.kind,
                            ExprKind::Unary(UnOp::Not, _) | ExprKind::DropTemps(_)
                        )
                    })
                    .and_then(|expr| assertion_condition(cx, expr))
                    .is_some_and(|condition| condition.hir_id == parent.hir_id),
                _ => false,
            }
        }
        ExprKind::Ret(Some(returned)) => returned.hir_id == value.hir_id,
        // The compiler lowers `value?` to a match over Try::branch(value).
        ExprKind::Call(_, [argument]) if argument.hir_id == value.hir_id => {
            matches!(
                cx.tcx.parent_hir_node(parent.hir_id),
                Node::Expr(Expr {
                    kind: ExprKind::Match(_, _, MatchSource::TryDesugar(scrutinee)),
                    ..
                }) if *scrutinee == parent.hir_id
            )
        }
        _ => false,
    }
}

fn resumes_unwind(cx: &LateContext<'_>, expr: &Expr<'_>) -> bool {
    if let ExprKind::Call(callee, _) = expr.kind
        && let ExprKind::Path(QPath::Resolved(_, path)) = callee.kind
        && let Res::Def(_, id) = path.res
    {
        return ty::print::with_no_trimmed_paths!(cx.tcx.def_path_str(id))
            == "std::panic::resume_unwind";
    }
    false
}

fn assertion_condition<'hir>(
    cx: &LateContext<'_>,
    mut expr: &'hir Expr<'hir>,
) -> Option<&'hir Expr<'hir>> {
    while let ExprKind::DropTemps(inner) = expr.kind {
        expr = inner;
    }
    let ExprKind::If(condition, ..) = expr.kind else {
        return None;
    };
    if !expr.span.macro_backtrace().any(|expansion| {
        expansion.macro_def_id.is_some_and(|id| {
            cx.tcx.crate_name(id.krate).as_str() == "core"
                && cx.tcx.item_name(id).as_str() == "assert"
        })
    }) {
        return None;
    }
    let mut condition = condition;
    while let ExprKind::DropTemps(inner) | ExprKind::Unary(UnOp::Not, inner) = condition.kind {
        condition = inner;
    }
    Some(condition)
}

fn paused(cx: &LateContext<'_>, expr: &Expr<'_>, starts_paused: bool) -> bool {
    // Inspect preceding statements in the enclosing blocks. A conditional pause
    // in another branch or later in this block cannot license this use.
    for (_, node) in cx.tcx.hir_parent_iter(expr.hir_id) {
        let Node::Block(block) = node else {
            continue;
        };
        for statement in block.stmts.iter().rev() {
            if statement.span.hi() > expr.span.lo() {
                continue;
            }
            if let StmtKind::Semi(statement) | StmtKind::Expr(statement) = statement.kind
                && let ExprKind::Call(callee, _) = statement.kind
                && let Some(id) = function(cx, callee)
            {
                match ty::print::with_no_trimmed_paths!(cx.tcx.def_path_str(id)).as_str() {
                    "tokio::time::pause" => return true,
                    "tokio::time::resume" => return false,
                    _ => {}
                }
            }
        }
    }

    starts_paused
}

fn starts_paused(cx: &LateContext<'_>, test_span: rustc_span::Span) -> bool {
    // The harness entry retains the attribute expansion even though the test
    // function body itself has an ordinary source span.
    test_span.macro_backtrace().any(|expansion| {
        cx.sess()
            .source_map()
            .span_to_snippet(expansion.call_site)
            .is_ok_and(|attr| {
                attr.split_whitespace()
                    .collect::<String>()
                    .contains("start_paused=true")
            })
    })
}

const UNTYPED_WEB_JSON_MSG: &str = "do not return untyped axum::Json<serde_json::Value>; return a typed Serialize response struct instead";

impl<'tcx> LateLintPass<'tcx> for UntypedWebJson {
    fn check_fn(
        &mut self,
        cx: &LateContext<'tcx>,
        fn_kind: FnKind<'tcx>,
        _fn_decl: &'tcx FnDecl<'tcx>,
        _body: &'tcx Body<'tcx>,
        span: Span,
        local_def_id: LocalDefId,
    ) {
        if cx.sess().opts.test
            || matches!(fn_kind, FnKind::Closure)
            || span.in_external_macro(cx.tcx.sess.source_map())
        {
            return;
        }
        let raw_output = cx
            .tcx
            .fn_sig(local_def_id)
            .instantiate_identity()
            .skip_binder()
            .output();
        let (is_async, ret_ty) = resolve_fn_return_ty(cx, local_def_id, raw_output);
        if is_forbidden_return_ty(cx, is_async, ret_ty) {
            self.flagged_fns.insert(local_def_id);
            cx.emit_span_lint(
                UNTYPED_WEB_JSON,
                span.source_callsite(),
                FlakeDiagnostic(UNTYPED_WEB_JSON_MSG.to_owned()),
            );
        }
    }

    fn check_expr(&mut self, cx: &LateContext<'tcx>, expr: &'tcx Expr<'tcx>) {
        if cx.sess().opts.test || expr.span.in_external_macro(cx.tcx.sess.source_map()) {
            return;
        }
        if !is_untyped_json_construction(cx, expr) {
            return;
        }
        let owner_def_id = expr.hir_id.owner.def_id;
        if self.flagged_fns.contains(&owner_def_id) {
            return;
        }
        if is_allowed_error_json_expr(cx, expr) {
            return;
        }
        cx.emit_span_lint(
            UNTYPED_WEB_JSON,
            expr.span.source_callsite(),
            FlakeDiagnostic(UNTYPED_WEB_JSON_MSG.to_owned()),
        );
    }
}

fn normalize_ty<'tcx>(cx: &LateContext<'tcx>, ty: ty::Ty<'tcx>) -> ty::Ty<'tcx> {
    cx.tcx
        .try_normalize_erasing_regions(cx.typing_env(), ty::Unnormalized::new(ty))
        .unwrap_or(ty)
}

fn future_output_ty<'tcx>(cx: &LateContext<'tcx>, ty: ty::Ty<'tcx>) -> Option<ty::Ty<'tcx>> {
    let ty = normalize_ty(cx, ty);
    let ty::Alias(_, alias_ty) = *ty.kind() else {
        return None;
    };
    let def_id = alias_ty.kind.try_to_opaque()?;
    let future_output_did = cx.tcx.lang_items().future_output()?;
    for clause in cx
        .tcx
        .item_bounds(def_id)
        .instantiate(cx.tcx, alias_ty.args)
        .skip_normalization()
    {
        if let ty::ClauseKind::Projection(proj) = clause.kind().skip_binder()
            && let ty::AliasTermKind::ProjectionTy { def_id: assoc_did } = proj.projection_term.kind
            && assoc_did == future_output_did
            && let Some(output) = proj.term.as_type()
        {
            return Some(normalize_ty(cx, output));
        }
    }
    None
}

fn peel_local_opaque<'tcx>(cx: &LateContext<'tcx>, mut ty: ty::Ty<'tcx>) -> ty::Ty<'tcx> {
    for _ in 0..8 {
        ty = normalize_ty(cx, ty);
        let ty::Alias(_, alias_ty) = *ty.kind() else {
            break;
        };
        let Some(def_id) = alias_ty.kind.try_to_opaque() else {
            break;
        };
        if !def_id.is_local() {
            break;
        }
        let hidden = cx
            .tcx
            .type_of(def_id)
            .instantiate(cx.tcx, alias_ty.args)
            .skip_normalization();
        if hidden == ty {
            break;
        }
        ty = hidden;
    }
    normalize_ty(cx, ty)
}

fn resolve_fn_return_ty<'tcx>(
    cx: &LateContext<'tcx>,
    local_def_id: LocalDefId,
    raw_output: ty::Ty<'tcx>,
) -> (bool, ty::Ty<'tcx>) {
    if let Some(output) = future_output_ty(cx, raw_output) {
        return (true, peel_local_opaque(cx, output));
    }
    let is_async = cx.tcx.asyncness(local_def_id).is_async();
    (is_async, peel_local_opaque(cx, raw_output))
}

fn is_untyped_json_payload<'tcx>(cx: &LateContext<'tcx>, ty: ty::Ty<'tcx>, depth: usize) -> bool {
    if depth > 8 {
        return false;
    }
    let ty = normalize_ty(cx, ty).peel_refs();
    if let Some(boxed) = ty.boxed_ty() {
        return is_untyped_json_payload(cx, boxed, depth + 1);
    }
    match *ty.kind() {
        ty::Slice(elem) | ty::Array(elem, _) => is_untyped_json_payload(cx, elem, depth + 1),
        ty::Tuple(elems) => elems
            .iter()
            .any(|elem| is_untyped_json_payload(cx, elem, depth + 1)),
        ty::Adt(adt_def, args) => {
            let did = adt_def.did();
            if did.is_local() {
                return false;
            }
            if cx.tcx.crate_name(did.krate).as_str() == "serde_json"
                && matches!(cx.tcx.item_name(did).as_str(), "Value" | "Map")
            {
                return true;
            }
            if cx.tcx.is_diagnostic_item(sym::Option, did)
                || cx.tcx.is_diagnostic_item(sym::Vec, did)
            {
                return args
                    .types()
                    .next()
                    .is_some_and(|inner| is_untyped_json_payload(cx, inner, depth + 1));
            }
            false
        }
        _ => false,
    }
}

fn is_axum_json_adt(cx: &LateContext<'_>, did: DefId) -> bool {
    !did.is_local()
        && matches!(cx.tcx.crate_name(did.krate).as_str(), "axum" | "axum_core")
        && cx.tcx.item_name(did).as_str() == "Json"
}

fn is_axum_json_value<'tcx>(cx: &LateContext<'tcx>, ty: ty::Ty<'tcx>) -> bool {
    let ty = normalize_ty(cx, ty).peel_refs();
    let ty::Adt(adt_def, args) = *ty.kind() else {
        return false;
    };
    is_axum_json_adt(cx, adt_def.did())
        && args
            .types()
            .next()
            .is_some_and(|inner| is_untyped_json_payload(cx, inner, 0))
}

fn is_http_status_code<'tcx>(cx: &LateContext<'tcx>, ty: ty::Ty<'tcx>) -> bool {
    let ty = normalize_ty(cx, ty).peel_refs();
    let ty::Adt(adt_def, _) = *ty.kind() else {
        return false;
    };
    let did = adt_def.did();
    !did.is_local()
        && cx.tcx.crate_name(did.krate).as_str() == "http"
        && cx.tcx.item_name(did).as_str() == "StatusCode"
}

fn result_ok_ty<'tcx>(cx: &LateContext<'tcx>, ty: ty::Ty<'tcx>) -> Option<ty::Ty<'tcx>> {
    let ty = normalize_ty(cx, ty);
    let ty::Adt(adt_def, args) = *ty.kind() else {
        return None;
    };
    if cx.tcx.is_diagnostic_item(sym::Result, adt_def.did()) {
        return args.types().next().map(|ok| peel_local_opaque(cx, ok));
    }
    None
}

fn is_status_json_value_tuple<'tcx>(cx: &LateContext<'tcx>, ty: ty::Ty<'tcx>) -> bool {
    let ty = normalize_ty(cx, ty);
    let ty::Tuple(elems) = *ty.kind() else {
        return false;
    };
    elems.len() == 2 && is_http_status_code(cx, elems[0]) && is_axum_json_value(cx, elems[1])
}

fn contains_axum_json_value<'tcx>(cx: &LateContext<'tcx>, ty: ty::Ty<'tcx>, depth: usize) -> bool {
    if depth > 8 {
        return false;
    }
    let ty = peel_local_opaque(cx, ty);
    if is_axum_json_value(cx, ty) {
        return true;
    }
    if let Some(boxed) = ty.boxed_ty() {
        return contains_axum_json_value(cx, boxed, depth + 1);
    }
    match *ty.kind() {
        ty::Tuple(elems) => elems
            .iter()
            .any(|elem| contains_axum_json_value(cx, elem, depth + 1)),
        ty::Adt(adt_def, args) => {
            if cx.tcx.is_diagnostic_item(sym::Option, adt_def.did()) {
                args.types()
                    .next()
                    .is_some_and(|inner| contains_axum_json_value(cx, inner, depth + 1))
            } else if let Some(ok_ty) = result_ok_ty(cx, ty) {
                contains_axum_json_value(cx, ok_ty, depth + 1)
            } else {
                false
            }
        }
        _ => false,
    }
}

fn is_forbidden_return_ty<'tcx>(
    cx: &LateContext<'tcx>,
    is_async: bool,
    ret_ty: ty::Ty<'tcx>,
) -> bool {
    if let Some(ok_ty) = result_ok_ty(cx, ret_ty) {
        return contains_axum_json_value(cx, ok_ty, 0);
    }
    if is_axum_json_value(cx, ret_ty) {
        return true;
    }
    if !contains_axum_json_value(cx, ret_ty, 0) {
        return false;
    }
    // Synchronous error-tuple builders `fn error(...) -> (StatusCode, Json<Value>)`
    // are permitted at the signature level; their body expressions are still checked.
    is_async || !is_status_json_value_tuple(cx, ret_ty)
}

fn is_json_ctor_or_from(cx: &LateContext<'_>, def_id: DefId) -> bool {
    if def_id.is_local() {
        return false;
    }
    if matches!(
        cx.tcx.crate_name(def_id.krate).as_str(),
        "axum" | "axum_core"
    ) && let Some(parent) = cx.tcx.opt_parent(def_id)
        && is_axum_json_adt(cx, parent)
    {
        return true;
    }
    let path = ty::print::with_no_trimmed_paths!(cx.tcx.def_path_str(def_id));
    matches!(
        path.as_str(),
        "core::convert::From::from" | "std::convert::From::from"
    )
}

fn is_untyped_json_construction<'tcx>(cx: &LateContext<'tcx>, expr: &'tcx Expr<'tcx>) -> bool {
    let expr_ty = cx.typeck_results().expr_ty(expr);
    match expr.kind {
        ExprKind::Struct(..) => is_axum_json_value(cx, expr_ty),
        ExprKind::Call(callee, _) => {
            is_axum_json_value(cx, expr_ty)
                && function(cx, callee).is_some_and(|id| is_json_ctor_or_from(cx, id))
        }
        ExprKind::MethodCall(..) => {
            if !is_axum_json_value(cx, expr_ty) {
                return false;
            }
            let Some(def_id) = cx.typeck_results().type_dependent_def_id(expr.hir_id) else {
                return false;
            };
            if def_id.is_local() {
                return false;
            }
            let path = ty::print::with_no_trimmed_paths!(cx.tcx.def_path_str(def_id));
            matches!(
                path.as_str(),
                "core::convert::Into::into" | "std::convert::Into::into"
            )
        }
        ExprKind::Path(_) => {
            if let Node::Expr(Expr {
                kind: ExprKind::Call(callee, _),
                ..
            }) = cx.tcx.parent_hir_node(expr.hir_id)
                && callee.hir_id == expr.hir_id
            {
                return false;
            }
            let ty::FnDef(def_id, args) = *expr_ty.kind() else {
                return false;
            };
            if !is_json_ctor_or_from(cx, def_id) {
                return false;
            }
            let ret = cx
                .tcx
                .fn_sig(def_id)
                .instantiate(cx.tcx, args.skip_binder())
                .skip_binder()
                .output();
            is_axum_json_value(cx, ret)
        }
        _ => false,
    }
}

enum StatusClass {
    ErrorConst,
    NonErrorConst,
    Dynamic,
}

fn classify_status_code_expr<'tcx>(cx: &LateContext<'tcx>, expr: &'tcx Expr<'tcx>) -> StatusClass {
    let ExprKind::Path(qpath) = expr.kind else {
        return StatusClass::Dynamic;
    };
    let res = cx.qpath_res(&qpath, expr.hir_id);
    let Res::Def(_, def_id) = res else {
        return StatusClass::Dynamic;
    };
    if def_id.is_local() || cx.tcx.crate_name(def_id.krate).as_str() != "http" {
        return StatusClass::Dynamic;
    }
    let const_name = cx.tcx.item_name(def_id);
    match const_name.as_str() {
        "BAD_REQUEST"
        | "UNAUTHORIZED"
        | "PAYMENT_REQUIRED"
        | "FORBIDDEN"
        | "NOT_FOUND"
        | "METHOD_NOT_ALLOWED"
        | "NOT_ACCEPTABLE"
        | "PROXY_AUTHENTICATION_REQUIRED"
        | "REQUEST_TIMEOUT"
        | "CONFLICT"
        | "GONE"
        | "LENGTH_REQUIRED"
        | "PRECONDITION_FAILED"
        | "PAYLOAD_TOO_LARGE"
        | "URI_TOO_LONG"
        | "UNSUPPORTED_MEDIA_TYPE"
        | "RANGE_NOT_SATISFIABLE"
        | "EXPECTATION_FAILED"
        | "IM_A_TEAPOT"
        | "MISDIRECTED_REQUEST"
        | "UNPROCESSABLE_ENTITY"
        | "LOCKED"
        | "FAILED_DEPENDENCY"
        | "TOO_EARLY"
        | "UPGRADE_REQUIRED"
        | "PRECONDITION_REQUIRED"
        | "TOO_MANY_REQUESTS"
        | "REQUEST_HEADER_FIELDS_TOO_LARGE"
        | "UNAVAILABLE_FOR_LEGAL_REASONS"
        | "INTERNAL_SERVER_ERROR"
        | "NOT_IMPLEMENTED"
        | "BAD_GATEWAY"
        | "SERVICE_UNAVAILABLE"
        | "GATEWAY_TIMEOUT"
        | "HTTP_VERSION_NOT_SUPPORTED"
        | "VARIANT_ALSO_NEGOTIATES"
        | "INSUFFICIENT_STORAGE"
        | "LOOP_DETECTED"
        | "NOT_EXTENDED"
        | "NETWORK_AUTHENTICATION_REQUIRED" => StatusClass::ErrorConst,
        _ => StatusClass::NonErrorConst,
    }
}

fn is_direct_result_err_arg<'tcx>(cx: &LateContext<'tcx>, expr: &'tcx Expr<'tcx>) -> bool {
    let Node::Expr(parent) = cx.tcx.parent_hir_node(expr.hir_id) else {
        return false;
    };
    let ExprKind::Call(callee, [arg]) = parent.kind else {
        return false;
    };
    if arg.hir_id != expr.hir_id {
        return false;
    }
    let Some(callee_did) = function(cx, callee) else {
        return false;
    };
    let variant_did = match cx.tcx.def_kind(callee_did) {
        rustc_hir::def::DefKind::Ctor(..) => match cx.tcx.opt_parent(callee_did) {
            Some(parent) => parent,
            None => return false,
        },
        _ => callee_did,
    };
    let Some(enum_did) = cx.tcx.opt_parent(variant_did) else {
        return false;
    };
    cx.tcx.is_diagnostic_item(sym::Result, enum_did)
        && cx.tcx.item_name(variant_did).as_str() == "Err"
}

fn is_error_type_name(name: &str) -> bool {
    name.ends_with("Error") || name.ends_with("ErrorResponse")
}

fn is_enclosing_error_builder<'tcx>(cx: &LateContext<'tcx>, expr: &'tcx Expr<'tcx>) -> bool {
    let owner_def_id = expr.hir_id.owner.def_id;
    let owner_node = cx.tcx.hir_owner_node(expr.hir_id.owner);
    match owner_node {
        rustc_hir::OwnerNode::Item(item) if matches!(item.kind, ItemKind::Fn { .. }) => {
            let raw_output = cx
                .tcx
                .fn_sig(owner_def_id)
                .instantiate_identity()
                .skip_binder()
                .output();
            let (is_async, ret_ty) = resolve_fn_return_ty(cx, owner_def_id, raw_output);
            if is_async {
                return false;
            }
            if is_status_json_value_tuple(cx, ret_ty) {
                return true;
            }
            let ty::Adt(adt_def, _) = *ret_ty.kind() else {
                return false;
            };
            is_error_type_name(cx.tcx.item_name(adt_def.did()).as_str())
        }
        rustc_hir::OwnerNode::ImplItem(impl_item)
            if matches!(impl_item.kind, rustc_hir::ImplItemKind::Fn(..)) =>
        {
            if cx.tcx.asyncness(owner_def_id).is_async() {
                return false;
            }
            let parent_impl = cx.tcx.local_parent(owner_def_id);
            let self_ty = normalize_ty(
                cx,
                cx.tcx
                    .type_of(parent_impl)
                    .instantiate_identity()
                    .skip_normalization(),
            );
            let ty::Adt(adt_def, _) = *self_ty.kind() else {
                return false;
            };
            is_error_type_name(cx.tcx.item_name(adt_def.did()).as_str())
        }
        _ => false,
    }
}

fn is_inside_err_mapping_closure<'tcx>(cx: &LateContext<'tcx>, expr: &'tcx Expr<'tcx>) -> bool {
    for (_, node) in cx.tcx.hir_parent_iter(expr.hir_id) {
        let Node::Expr(closure) = node else {
            continue;
        };
        if !matches!(closure.kind, ExprKind::Closure(..)) {
            continue;
        }
        let Node::Expr(parent) = cx.tcx.parent_hir_node(closure.hir_id) else {
            return false;
        };
        let ExprKind::MethodCall(_, receiver, [arg], _) = parent.kind else {
            return false;
        };
        if arg.hir_id != closure.hir_id {
            return false;
        }
        let Some(def_id) = cx.typeck_results().type_dependent_def_id(parent.hir_id) else {
            return false;
        };
        if def_id.is_local() || cx.tcx.crate_name(def_id.krate).as_str() != "core" {
            return false;
        }
        let receiver_ty =
            normalize_ty(cx, cx.typeck_results().expr_ty_adjusted(receiver)).peel_refs();
        let ty::Adt(adt_def, _) = *receiver_ty.kind() else {
            return false;
        };
        return match cx.tcx.item_name(def_id).as_str() {
            "map_err" => cx.tcx.is_diagnostic_item(sym::Result, adt_def.did()),
            "ok_or_else" => cx.tcx.is_diagnostic_item(sym::Option, adt_def.did()),
            _ => false,
        };
    }
    false
}

fn is_allowed_error_json_expr<'tcx>(cx: &LateContext<'tcx>, expr: &'tcx Expr<'tcx>) -> bool {
    let Node::Expr(parent_tuple) = cx.tcx.parent_hir_node(expr.hir_id) else {
        return false;
    };
    let ExprKind::Tup([status_expr, json_expr]) = parent_tuple.kind else {
        return false;
    };
    if json_expr.hir_id != expr.hir_id {
        return false;
    }
    if !is_http_status_code(cx, cx.typeck_results().expr_ty(status_expr)) {
        return false;
    }
    match classify_status_code_expr(cx, status_expr) {
        StatusClass::ErrorConst => true,
        StatusClass::NonErrorConst => false,
        StatusClass::Dynamic => {
            is_direct_result_err_arg(cx, parent_tuple)
                || is_inside_err_mapping_closure(cx, expr)
                || is_enclosing_error_builder(cx, expr)
        }
    }
}
