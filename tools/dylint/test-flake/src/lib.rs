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
    generic_json_params: HashMap<LocalDefId, HashSet<u32>>,
    status_error_builders: HashMap<LocalDefId, bool>,
    into_response_adts: Option<HashSet<DefId>>,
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
        let sig = cx
            .tcx
            .fn_sig(local_def_id)
            .instantiate_identity()
            .skip_binder();
        let (is_async, ret_ty) = resolve_fn_return_ty(cx, local_def_id, sig.output());
        let has_untyped_param = sig
            .inputs()
            .iter()
            .any(|&input| is_untyped_json_payload(cx, input));
        let is_public = cx.tcx.visibility(local_def_id).is_public();
        if is_forbidden_return_ty(cx, is_async, is_public, has_untyped_param, ret_ty) {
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
        let owner_def_id = expr.hir_id.owner.def_id;
        if self.flagged_fns.contains(&owner_def_id) {
            return;
        }

        // 1. Direct untyped Json<...> construction, conversion, or ctor reference.
        if is_untyped_json_construction(cx, expr) {
            if !self.is_allowed_error_json_expr(cx, expr) {
                self.emit_untyped(cx, expr.span);
            }
            return;
        }

        // 2. Converting an existing untyped Json<...> or (StatusCode, Json<...>) via into_response().
        if let Some(receiver) = into_response_receiver(cx, expr) {
            let recv_ty = cx.typeck_results().expr_ty_adjusted(receiver);
            if contains_axum_json_value(cx, recv_ty)
                && !self.is_allowed_into_response_receiver(cx, receiver)
            {
                self.emit_untyped(cx, expr.span);
                return;
            }
        }

        // 3. Calls to local helpers:
        //    (a) generic helpers that instantiate Json<T> with an untyped JSON payload;
        //    (b) dynamic-status error builders called with a non-4xx/5xx status.
        if let Some((callee_did, generic_args, call_args)) = local_call_target(cx, expr) {
            if self.generic_call_hides_untyped_json(cx, callee_did, generic_args)
                && !self.is_allowed_error_json_expr(cx, expr)
            {
                self.emit_untyped(cx, expr.span);
                return;
            }
            if self.is_local_status_error_builder(cx, callee_did) {
                for arg in call_args {
                    if is_http_status_code(cx, cx.typeck_results().expr_ty(arg))
                        && !matches!(classify_status_code_expr(cx, arg), StatusClass::ErrorConst)
                    {
                        self.emit_untyped(cx, expr.span);
                        return;
                    }
                }
            }
        }
    }
}

impl UntypedWebJson {
    fn emit_untyped(&self, cx: &LateContext<'_>, span: Span) {
        cx.emit_span_lint(
            UNTYPED_WEB_JSON,
            span.source_callsite(),
            FlakeDiagnostic(UNTYPED_WEB_JSON_MSG.to_owned()),
        );
    }

    fn into_response_adts(&mut self, cx: &LateContext<'_>) -> &HashSet<DefId> {
        self.into_response_adts.get_or_insert_with(|| {
            let mut adts = HashSet::new();
            for item_id in cx.tcx.hir_free_items() {
                let item = cx.tcx.hir_item(item_id);
                if !matches!(item.kind, ItemKind::Impl(..)) {
                    continue;
                }
                let impl_did = item.owner_id.def_id;
                let Some(trait_did) = cx.tcx.impl_opt_trait_id(impl_did) else {
                    continue;
                };
                if !is_into_response_trait(cx, trait_did) {
                    continue;
                }
                let self_ty = normalize_ty(
                    cx,
                    cx.tcx
                        .type_of(impl_did)
                        .instantiate_identity()
                        .skip_normalization(),
                );
                if let ty::Adt(adt_def, _) = *self_ty.kind() {
                    adts.insert(adt_def.did());
                }
            }
            adts
        })
    }

    fn generic_call_hides_untyped_json<'tcx>(
        &mut self,
        cx: &LateContext<'tcx>,
        callee_did: LocalDefId,
        generic_args: ty::GenericArgsRef<'tcx>,
    ) -> bool {
        let untyped_arg_indices: Vec<u32> = generic_args
            .iter()
            .enumerate()
            .filter_map(|(idx, arg)| {
                let ty = arg.as_type()?;
                is_untyped_json_payload(cx, ty).then_some(idx as u32)
            })
            .collect();
        if untyped_arg_indices.is_empty() {
            return false;
        }
        let tainted_params = self
            .generic_json_params
            .entry(callee_did)
            .or_insert_with(|| collect_json_param_indices(cx, callee_did));
        untyped_arg_indices
            .iter()
            .any(|idx| tainted_params.contains(idx))
    }

    fn is_local_status_error_builder<'tcx>(
        &mut self,
        cx: &LateContext<'tcx>,
        callee_did: LocalDefId,
    ) -> bool {
        if let Some(&cached) = self.status_error_builders.get(&callee_did) {
            return cached;
        }
        let result = compute_is_local_status_error_builder(cx, callee_did);
        self.status_error_builders.insert(callee_did, result);
        result
    }

    fn is_enclosing_error_builder<'tcx>(
        &mut self,
        cx: &LateContext<'tcx>,
        expr: &'tcx Expr<'tcx>,
        status_expr: &'tcx Expr<'tcx>,
    ) -> bool {
        let owner_def_id = expr.hir_id.owner.def_id;
        let owner_node = cx.tcx.hir_owner_node(expr.hir_id.owner);
        match owner_node {
            rustc_hir::OwnerNode::Item(item) if matches!(item.kind, ItemKind::Fn { .. }) => {
                if cx.tcx.visibility(owner_def_id).is_public() {
                    return false;
                }
                let sig = cx
                    .tcx
                    .fn_sig(owner_def_id)
                    .instantiate_identity()
                    .skip_binder();
                let (is_async, ret_ty) = resolve_fn_return_ty(cx, owner_def_id, sig.output());
                if is_async {
                    return false;
                }
                if sig
                    .inputs()
                    .iter()
                    .any(|&input| is_untyped_json_payload(cx, input))
                {
                    return false;
                }
                let ItemKind::Fn { body, .. } = item.kind else {
                    return false;
                };
                if !is_fn_status_param_expr(cx, body, status_expr) {
                    return false;
                }
                if is_status_json_value_tuple(cx, ret_ty) {
                    return true;
                }
                let ty::Adt(adt_def, args) = *ret_ty.kind() else {
                    return false;
                };
                let did = adt_def.did();
                did.is_local()
                    && self.into_response_adts(cx).contains(&did)
                    && !adt_holds_status_or_untyped_json(cx, adt_def, args)
            }
            _ => false,
        }
    }

    fn is_enclosing_into_response_error_impl<'tcx>(
        &self,
        cx: &LateContext<'tcx>,
        expr: &'tcx Expr<'tcx>,
    ) -> bool {
        let owner_def_id = expr.hir_id.owner.def_id;
        let rustc_hir::OwnerNode::ImplItem(impl_item) = cx.tcx.hir_owner_node(expr.hir_id.owner)
        else {
            return false;
        };
        if !matches!(impl_item.kind, rustc_hir::ImplItemKind::Fn(..))
            || cx.tcx.asyncness(owner_def_id).is_async()
            || impl_item.ident.name.as_str() != "into_response"
        {
            return false;
        }
        let parent_impl = cx.tcx.local_parent(owner_def_id);
        let Some(trait_did) = cx.tcx.impl_opt_trait_id(parent_impl) else {
            return false;
        };
        if !is_into_response_trait(cx, trait_did) {
            return false;
        }
        let self_ty = normalize_ty(
            cx,
            cx.tcx
                .type_of(parent_impl)
                .instantiate_identity()
                .skip_normalization(),
        );
        let ty::Adt(adt_def, args) = *self_ty.kind() else {
            return false;
        };
        adt_def.did().is_local()
            && adt_def.all_fields().next().is_some()
            && !adt_holds_status_or_untyped_json(cx, adt_def, args)
    }

    fn is_allowed_error_json_expr<'tcx>(
        &mut self,
        cx: &LateContext<'tcx>,
        expr: &'tcx Expr<'tcx>,
    ) -> bool {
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
            StatusClass::MixedConst => self.is_enclosing_into_response_error_impl(cx, expr),
            StatusClass::Dynamic => self.is_enclosing_error_builder(cx, expr, status_expr),
        }
    }

    fn is_allowed_into_response_receiver<'tcx>(
        &mut self,
        cx: &LateContext<'tcx>,
        receiver: &'tcx Expr<'tcx>,
    ) -> bool {
        // Avoid double-reporting when the receiver itself is an inline Json<...>
        // construction that check_expr already evaluates directly.
        if is_untyped_json_construction(cx, receiver) {
            return true;
        }
        // A call to a local status error builder (`error_helper(StatusCode::NOT_FOUND, ...).into_response()`)
        // is already vetted at the call expression itself.
        if let Some((callee_did, _, _)) = local_call_target(cx, receiver)
            && self.is_local_status_error_builder(cx, callee_did)
        {
            return true;
        }
        let ExprKind::Tup([status_expr, json_expr]) = receiver.kind else {
            return false;
        };
        // Avoid double-reporting when the second element is an inline Json<...>
        // construction already checked directly by check_expr.
        if is_untyped_json_construction(cx, json_expr) {
            return true;
        }
        if !is_http_status_code(cx, cx.typeck_results().expr_ty(status_expr)) {
            return false;
        }
        match classify_status_code_expr(cx, status_expr) {
            StatusClass::ErrorConst => true,
            StatusClass::NonErrorConst => false,
            StatusClass::MixedConst => self.is_enclosing_into_response_error_impl(cx, receiver),
            StatusClass::Dynamic => self.is_enclosing_error_builder(cx, receiver, status_expr),
        }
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
    let mut visited = HashSet::new();
    loop {
        ty = normalize_ty(cx, ty);
        let ty::Alias(_, alias_ty) = *ty.kind() else {
            break;
        };
        let Some(def_id) = alias_ty.kind.try_to_opaque() else {
            break;
        };
        if !def_id.is_local() || !visited.insert(def_id) {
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

fn is_standard_container_adt(cx: &LateContext<'_>, did: DefId) -> bool {
    if cx.tcx.is_diagnostic_item(sym::Option, did)
        || cx.tcx.is_diagnostic_item(sym::Vec, did)
        || cx.tcx.is_diagnostic_item(sym::HashMap, did)
        || cx.tcx.is_diagnostic_item(sym::BTreeMap, did)
        || cx.tcx.is_diagnostic_item(sym::Cow, did)
    {
        return true;
    }
    matches!(
        cx.tcx.crate_name(did.krate).as_str(),
        "std" | "alloc" | "core" | "hashbrown" | "indexmap"
    ) && matches!(
        cx.tcx.item_name(did).as_str(),
        "HashMap" | "BTreeMap" | "IndexMap" | "VecDeque" | "LinkedList" | "Cow"
    )
}

fn is_untyped_json_payload<'tcx>(cx: &LateContext<'tcx>, ty: ty::Ty<'tcx>) -> bool {
    let mut visited = HashSet::new();
    is_untyped_json_payload_inner(cx, ty, &mut visited)
}

fn is_untyped_json_payload_inner<'tcx>(
    cx: &LateContext<'tcx>,
    ty: ty::Ty<'tcx>,
    visited: &mut HashSet<ty::Ty<'tcx>>,
) -> bool {
    let ty = normalize_ty(cx, ty).peel_refs();
    if !visited.insert(ty) {
        return false;
    }
    if let Some(boxed) = ty.boxed_ty() {
        return is_untyped_json_payload_inner(cx, boxed, visited);
    }
    match *ty.kind() {
        ty::Slice(elem) | ty::Array(elem, _) => is_untyped_json_payload_inner(cx, elem, visited),
        ty::Tuple(elems) => elems
            .iter()
            .any(|elem| is_untyped_json_payload_inner(cx, elem, visited)),
        ty::Adt(adt_def, args) => {
            let did = adt_def.did();
            if did.is_local() {
                if adt_def.is_struct() {
                    let fields = &adt_def.non_enum_variant().fields;
                    if fields.len() == 1 {
                        let field_ty = fields.raw[0].ty(cx.tcx, args).skip_normalization();
                        return is_untyped_json_payload_inner(cx, field_ty, visited);
                    }
                }
                return false;
            }
            if cx.tcx.crate_name(did.krate).as_str() == "serde_json"
                && matches!(cx.tcx.item_name(did).as_str(), "Value" | "Map")
            {
                return true;
            }
            if is_standard_container_adt(cx, did) {
                return args
                    .types()
                    .any(|inner| is_untyped_json_payload_inner(cx, inner, visited));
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

fn is_into_response_trait(cx: &LateContext<'_>, did: DefId) -> bool {
    !did.is_local()
        && matches!(cx.tcx.crate_name(did.krate).as_str(), "axum" | "axum_core")
        && cx.tcx.item_name(did).as_str() == "IntoResponse"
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
            .is_some_and(|inner| is_untyped_json_payload(cx, inner))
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

fn result_ok_err_tys<'tcx>(
    cx: &LateContext<'tcx>,
    ty: ty::Ty<'tcx>,
) -> Option<(ty::Ty<'tcx>, ty::Ty<'tcx>)> {
    let ty = normalize_ty(cx, ty);
    let ty::Adt(adt_def, args) = *ty.kind() else {
        return None;
    };
    if cx.tcx.is_diagnostic_item(sym::Result, adt_def.did()) {
        let mut types = args.types();
        let ok = peel_local_opaque(cx, types.next()?);
        let err = peel_local_opaque(cx, types.next()?);
        return Some((ok, err));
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

fn contains_axum_json_value<'tcx>(cx: &LateContext<'tcx>, ty: ty::Ty<'tcx>) -> bool {
    let mut visited = HashSet::new();
    contains_axum_json_value_inner(cx, ty, &mut visited)
}

fn contains_axum_json_value_inner<'tcx>(
    cx: &LateContext<'tcx>,
    ty: ty::Ty<'tcx>,
    visited: &mut HashSet<ty::Ty<'tcx>>,
) -> bool {
    let ty = peel_local_opaque(cx, ty);
    if !visited.insert(ty) {
        return false;
    }
    if is_axum_json_value(cx, ty) {
        return true;
    }
    if let Some(boxed) = ty.boxed_ty() {
        return contains_axum_json_value_inner(cx, boxed, visited);
    }
    match *ty.kind() {
        ty::Tuple(elems) => elems
            .iter()
            .any(|elem| contains_axum_json_value_inner(cx, elem, visited)),
        ty::Adt(adt_def, args) => {
            if cx.tcx.is_diagnostic_item(sym::Option, adt_def.did()) {
                args.types()
                    .next()
                    .is_some_and(|inner| contains_axum_json_value_inner(cx, inner, visited))
            } else if let Some((ok_ty, err_ty)) = result_ok_err_tys(cx, ty) {
                contains_axum_json_value_inner(cx, ok_ty, visited)
                    || (contains_axum_json_value_inner(cx, err_ty, visited)
                        && !is_status_json_value_tuple(cx, err_ty))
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
    is_public: bool,
    has_untyped_param: bool,
    ret_ty: ty::Ty<'tcx>,
) -> bool {
    if let Some((ok_ty, err_ty)) = result_ok_err_tys(cx, ret_ty) {
        if contains_axum_json_value(cx, ok_ty) {
            return true;
        }
        return contains_axum_json_value(cx, err_ty) && !is_status_json_value_tuple(cx, err_ty);
    }
    if is_axum_json_value(cx, ret_ty) {
        return true;
    }
    if !contains_axum_json_value(cx, ret_ty) {
        return false;
    }
    // Only private synchronous error-tuple helpers that take no untyped JSON
    // payload parameter (`fn error(status: StatusCode, msg: &str) -> (StatusCode, Json<Value>)`)
    // are permitted at the signature level; their body and call sites are still checked.
    is_async || is_public || has_untyped_param || !is_status_json_value_tuple(cx, ret_ty)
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
        ExprKind::Call(..) | ExprKind::MethodCall(..) => is_axum_json_value(cx, expr_ty),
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

fn into_response_receiver<'tcx>(
    cx: &LateContext<'tcx>,
    expr: &'tcx Expr<'tcx>,
) -> Option<&'tcx Expr<'tcx>> {
    match expr.kind {
        ExprKind::MethodCall(segment, receiver, [], _)
            if segment.ident.name.as_str() == "into_response" =>
        {
            let def_id = cx.typeck_results().type_dependent_def_id(expr.hir_id)?;
            let trait_did = cx.tcx.opt_parent(def_id)?;
            is_into_response_trait(cx, trait_did).then_some(receiver)
        }
        ExprKind::Call(callee, [arg]) => {
            let def_id = function(cx, callee)?;
            if cx.tcx.item_name(def_id).as_str() != "into_response" {
                return None;
            }
            let trait_did = cx.tcx.opt_parent(def_id)?;
            is_into_response_trait(cx, trait_did).then_some(arg)
        }
        _ => None,
    }
}

fn local_call_target<'tcx>(
    cx: &LateContext<'tcx>,
    expr: &'tcx Expr<'tcx>,
) -> Option<(LocalDefId, ty::GenericArgsRef<'tcx>, &'tcx [Expr<'tcx>])> {
    match expr.kind {
        ExprKind::Call(callee, args) => {
            let ty::FnDef(def_id, generic_args) = *cx.typeck_results().expr_ty(callee).kind()
            else {
                return None;
            };
            let local_did = def_id.as_local()?;
            matches!(
                cx.tcx.def_kind(def_id),
                rustc_hir::def::DefKind::Fn | rustc_hir::def::DefKind::AssocFn
            )
            .then_some((local_did, generic_args.skip_binder(), args))
        }
        ExprKind::MethodCall(_, _, args, _) => {
            let def_id = cx.typeck_results().type_dependent_def_id(expr.hir_id)?;
            let local_did = def_id.as_local()?;
            let generic_args = cx.typeck_results().node_args(expr.hir_id);
            matches!(
                cx.tcx.def_kind(def_id),
                rustc_hir::def::DefKind::Fn | rustc_hir::def::DefKind::AssocFn
            )
            .then_some((local_did, generic_args, args))
        }
        _ => None,
    }
}

fn collect_json_param_indices<'tcx>(
    cx: &LateContext<'tcx>,
    callee_did: LocalDefId,
) -> HashSet<u32> {
    let mut params = HashSet::new();
    let typeck = cx.tcx.typeck(callee_did);
    for (_, &node_ty) in typeck.node_types().items_in_stable_order() {
        let node_ty = node_ty.peel_refs();
        if let ty::Adt(adt_def, args) = *node_ty.kind()
            && is_axum_json_adt(cx, adt_def.did())
            && let Some(inner) = args.types().next()
        {
            for arg in inner.walk() {
                if let Some(t) = arg.as_type()
                    && let ty::Param(param) = *t.kind()
                {
                    params.insert(param.index);
                }
            }
        }
    }
    params
}

fn compute_is_local_status_error_builder<'tcx>(
    cx: &LateContext<'tcx>,
    callee_did: LocalDefId,
) -> bool {
    let sig = cx
        .tcx
        .fn_sig(callee_did)
        .instantiate_identity()
        .skip_binder();
    if !sig
        .inputs()
        .iter()
        .any(|&input| is_http_status_code(cx, input))
    {
        return false;
    }
    let (_, ret_ty) = resolve_fn_return_ty(cx, callee_did, sig.output());
    if is_status_json_value_tuple(cx, ret_ty) {
        return true;
    }
    cx.tcx
        .typeck(callee_did)
        .node_types()
        .items_in_stable_order()
        .into_iter()
        .any(|(_, &node_ty)| is_axum_json_value(cx, node_ty))
}

fn adt_holds_status_or_untyped_json<'tcx>(
    cx: &LateContext<'tcx>,
    adt_def: ty::AdtDef<'tcx>,
    args: ty::GenericArgsRef<'tcx>,
) -> bool {
    adt_def.all_fields().any(|field| {
        let field_ty = field.ty(cx.tcx, args).skip_normalization();
        is_http_status_code(cx, field_ty)
            || is_untyped_json_payload(cx, field_ty)
            || contains_axum_json_value(cx, field_ty)
    })
}

fn is_fn_status_param_expr(
    cx: &LateContext<'_>,
    body_id: rustc_hir::BodyId,
    status_expr: &Expr<'_>,
) -> bool {
    let ExprKind::Path(qpath) = status_expr.kind else {
        return false;
    };
    let Res::Local(local_hir_id) = cx.qpath_res(&qpath, status_expr.hir_id) else {
        return false;
    };
    let body = cx.tcx.hir_body(body_id);
    body.params.iter().any(|param| {
        matches!(
            param.pat.kind,
            PatKind::Binding(rustc_hir::BindingMode::NONE, hir_id, _, None)
                if hir_id == local_hir_id
        )
    })
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum StatusClass {
    ErrorConst,
    NonErrorConst,
    MixedConst,
    Dynamic,
}

fn combine_status_classes(mut iter: impl Iterator<Item = StatusClass>) -> StatusClass {
    let Some(first) = iter.next() else {
        return StatusClass::Dynamic;
    };
    if first == StatusClass::Dynamic {
        return StatusClass::Dynamic;
    }
    let mut saw_error = matches!(first, StatusClass::ErrorConst | StatusClass::MixedConst);
    let mut saw_non_error = matches!(first, StatusClass::NonErrorConst | StatusClass::MixedConst);
    for next in iter {
        match next {
            StatusClass::Dynamic => return StatusClass::Dynamic,
            StatusClass::ErrorConst => saw_error = true,
            StatusClass::NonErrorConst => saw_non_error = true,
            StatusClass::MixedConst => {
                saw_error = true;
                saw_non_error = true;
            }
        }
    }
    match (saw_error, saw_non_error) {
        (true, false) => StatusClass::ErrorConst,
        (false, true) => StatusClass::NonErrorConst,
        (true, true) => StatusClass::MixedConst,
        (false, false) => StatusClass::Dynamic,
    }
}

fn classify_status_code_expr<'tcx>(cx: &LateContext<'tcx>, expr: &'tcx Expr<'tcx>) -> StatusClass {
    let mut visited = HashSet::new();
    classify_status_code_expr_inner(cx, expr, None, &mut visited)
}

fn classify_status_code_expr_inner<'tcx>(
    cx: &LateContext<'tcx>,
    expr: &'tcx Expr<'tcx>,
    tuple_index: Option<usize>,
    visited: &mut HashSet<rustc_hir::HirId>,
) -> StatusClass {
    if !visited.insert(expr.hir_id) {
        return StatusClass::Dynamic;
    }
    match expr.kind {
        ExprKind::Block(block, _) => block.expr.map_or(StatusClass::Dynamic, |tail| {
            classify_status_code_expr_inner(cx, tail, tuple_index, visited)
        }),
        ExprKind::DropTemps(inner) => {
            classify_status_code_expr_inner(cx, inner, tuple_index, visited)
        }
        ExprKind::Tup(elems) => {
            let Some(idx) = tuple_index else {
                return StatusClass::Dynamic;
            };
            elems.get(idx).map_or(StatusClass::Dynamic, |elem| {
                classify_status_code_expr_inner(cx, elem, None, visited)
            })
        }
        ExprKind::If(_, then_expr, Some(else_expr)) => combine_status_classes(
            [
                classify_status_code_expr_inner(cx, then_expr, tuple_index, visited),
                classify_status_code_expr_inner(cx, else_expr, tuple_index, visited),
            ]
            .into_iter(),
        ),
        ExprKind::Match(_, arms, _) => combine_status_classes(
            arms.iter()
                .map(|arm| classify_status_code_expr_inner(cx, arm.body, tuple_index, visited)),
        ),
        ExprKind::Path(qpath) if tuple_index.is_none() => match cx.qpath_res(&qpath, expr.hir_id) {
            Res::Def(rustc_hir::def::DefKind::Const { .. }, def_id) if def_id.is_local() => {
                let local_did = def_id.expect_local();
                let body = cx.tcx.hir_body_owned_by(local_did);
                classify_status_code_expr_inner(cx, body.value, None, visited)
            }
            Res::Def(_, def_id)
                if !def_id.is_local() && cx.tcx.crate_name(def_id.krate).as_str() == "http" =>
            {
                classify_http_status_const(cx.tcx.item_name(def_id).as_str())
            }
            Res::Local(binding_hir_id) => {
                classify_local_status_binding(cx, binding_hir_id, visited)
            }
            _ => StatusClass::Dynamic,
        },
        _ => StatusClass::Dynamic,
    }
}

fn classify_local_status_binding<'tcx>(
    cx: &LateContext<'tcx>,
    binding_hir_id: rustc_hir::HirId,
    visited: &mut HashSet<rustc_hir::HirId>,
) -> StatusClass {
    let Node::Pat(pat) = cx.tcx.hir_node(binding_hir_id) else {
        return StatusClass::Dynamic;
    };
    // Mutable bindings can be reassigned after initialization.
    let PatKind::Binding(rustc_hir::BindingMode::NONE, _, _, None) = pat.kind else {
        return StatusClass::Dynamic;
    };
    match cx.tcx.parent_hir_node(binding_hir_id) {
        Node::LetStmt(local) => local.init.map_or(StatusClass::Dynamic, |init| {
            classify_status_code_expr_inner(cx, init, None, visited)
        }),
        Node::Pat(parent_pat) => {
            let PatKind::Tuple(subpats, ddpos) = parent_pat.kind else {
                return StatusClass::Dynamic;
            };
            if ddpos.as_opt_usize().is_some() {
                return StatusClass::Dynamic;
            }
            let Some(idx) = subpats.iter().position(|sub| sub.hir_id == binding_hir_id) else {
                return StatusClass::Dynamic;
            };
            let Node::LetStmt(local) = cx.tcx.parent_hir_node(parent_pat.hir_id) else {
                return StatusClass::Dynamic;
            };
            local.init.map_or(StatusClass::Dynamic, |init| {
                classify_status_code_expr_inner(cx, init, Some(idx), visited)
            })
        }
        _ => StatusClass::Dynamic,
    }
}

fn classify_http_status_const(const_name: &str) -> StatusClass {
    match const_name {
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
