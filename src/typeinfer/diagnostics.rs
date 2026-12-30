//! Declaration-level compiler diagnostics implemented on top of the type
//! engine's universe. Kept separate from the inference walk to keep files small.
#![allow(
    clippy::single_match,
    clippy::if_same_then_else,
    clippy::match_like_matches_macro,
    clippy::needless_borrow,
    clippy::useless_format,
    clippy::collapsible_match,
    clippy::len_zero,
    clippy::unnecessary_unwrap,
    clippy::needless_bool
)]

use super::*;
use crate::typeenv::Visibility;
use java_lang::Span;
use java_lang::ast::{
    Annotation, AnnotationInterfaceDecl, AnnotationInterfaceMember, ClassDecl, ConstructorDecl,
    EnumDecl, FieldDecl, InterfaceDecl, InterfaceMemberDecl, MethodDecl, Modifier, RecordBodyDecl,
    RecordDecl, ThrowsClause, TryResource, TypeDecl, TypeParameters,
};

fn has_public(mods: &[Modifier]) -> bool {
    mods.iter().any(|m| matches!(m, Modifier::Public(_)))
}
fn has_protected(mods: &[Modifier]) -> bool {
    mods.iter().any(|m| matches!(m, Modifier::Protected(_)))
}
fn has_private(mods: &[Modifier]) -> bool {
    mods.iter().any(|m| matches!(m, Modifier::Private(_)))
}
fn has_static(mods: &[Modifier]) -> bool {
    mods.iter().any(|m| matches!(m, Modifier::Static(_)))
}
fn has_abstract(mods: &[Modifier]) -> bool {
    mods.iter().any(|m| matches!(m, Modifier::Abstract(_)))
}
fn has_final(mods: &[Modifier]) -> bool {
    mods.iter().any(|m| matches!(m, Modifier::Final(_)))
}
fn has_default(mods: &[Modifier]) -> bool {
    mods.iter().any(|m| matches!(m, Modifier::Default(_)))
}
fn has_native(mods: &[Modifier]) -> bool {
    mods.iter().any(|m| matches!(m, Modifier::Native(_)))
}
fn has_sealed(mods: &[Modifier]) -> bool {
    mods.iter().any(|m| matches!(m, Modifier::Sealed(_)))
}
fn has_non_sealed(mods: &[Modifier]) -> bool {
    mods.iter().any(|m| matches!(m, Modifier::NonSealed(_)))
}

fn annotation_name(annotation: &Annotation) -> String {
    annotation
        .path()
        .segments
        .iter()
        .map(|segment| segment.ident.name.as_str())
        .collect::<Vec<_>>()
        .join(".")
}

fn annotation_span(mods: &[Modifier], name: &str) -> Option<Span> {
    mods.iter().find_map(|m| match m {
        Modifier::Annotation(annotation) => {
            let full = annotation_name(annotation);
            (full == name || full.rsplit('.').next() == Some(name)).then(|| annotation.span())
        }
        _ => None,
    })
}

fn has_annotation(mods: &[Modifier], name: &str) -> bool {
    annotation_span(mods, name).is_some()
}

impl Engine<'_> {
    pub(super) fn type_decl_modifiers(decl: &TypeDecl) -> (bool, bool, bool, bool) {
        match decl {
            TypeDecl::Class(c) => (
                has_final(&c.modifiers),
                has_abstract(&c.modifiers),
                has_sealed(&c.modifiers),
                has_non_sealed(&c.modifiers),
            ),
            TypeDecl::Interface(i) => (
                has_final(&i.modifiers),
                true,
                has_sealed(&i.modifiers),
                has_non_sealed(&i.modifiers),
            ),
            TypeDecl::Enum(e) => (has_final(&e.modifiers), false, false, false),
            TypeDecl::Record(r) => (true, has_abstract(&r.modifiers), false, false),
            TypeDecl::AnnotationType(a) => (
                false,
                true,
                has_sealed(&a.modifiers),
                has_non_sealed(&a.modifiers),
            ),
            TypeDecl::Empty(_) => (false, false, false, false),
        }
    }

    pub(super) fn report_span(&mut self, span: Span, code: &'static str, message: String) {
        self.report_span_severity(span, code, message, 1);
    }

    /// Reports a span that is already in original-document coordinates (for
    /// example a span stored in a `ClassInfo`/`MemberInfo`), without applying
    /// the repair offset map a second time.
    pub(super) fn report_span_original(&mut self, span: Span, code: &'static str, message: String) {
        let start = span.start();
        let end = span.end().max(start);
        let diagnostic = crate::diagnostics::Diagnostic {
            start,
            end,
            severity: 1,
            code,
            message,
            from_type: None,
            to_type: None,
            castable: false,
            unwrap_optional: false,
            conversion_context: crate::diagnostics::ConversionContext::Other,
        };
        if self.flow_target {
            self.flow_diagnostics.push(diagnostic);
        } else {
            self.analysis.diagnostics.push(diagnostic);
        }
    }

    pub(super) fn report_span_original_warning(
        &mut self,
        span: Span,
        code: &'static str,
        message: String,
    ) {
        let start = span.start();
        let end = span.end().max(start);
        let diagnostic = crate::diagnostics::Diagnostic {
            start,
            end,
            severity: 2,
            code,
            message,
            from_type: None,
            to_type: None,
            castable: false,
            unwrap_optional: false,
            conversion_context: crate::diagnostics::ConversionContext::Other,
        };
        if self.flow_target {
            self.flow_diagnostics.push(diagnostic);
        } else {
            self.analysis.diagnostics.push(diagnostic);
        }
    }

    fn report_span_warning(&mut self, span: Span, code: &'static str, message: String) {
        self.report_span_severity(span, code, message, 2);
    }

    fn report_span_severity(
        &mut self,
        span: Span,
        code: &'static str,
        message: String,
        severity: u8,
    ) {
        self.report_with_meta(
            span,
            code,
            message,
            severity,
            None,
            None,
            false,
            false,
            crate::diagnostics::ConversionContext::Other,
        );
    }

    #[allow(clippy::too_many_arguments)]
    fn report_with_meta(
        &mut self,
        span: Span,
        code: &'static str,
        message: String,
        severity: u8,
        from_type: Option<TypeId>,
        to_type: Option<TypeId>,
        castable: bool,
        unwrap_optional: bool,
        conversion_context: crate::diagnostics::ConversionContext,
    ) {
        let start = span.start();
        let end = span.end().max(start);
        if self.synthetic(start, end) {
            return;
        }
        let (start, end) = self.mapped(start, end);
        let diagnostic = crate::diagnostics::Diagnostic {
            start,
            end: end.max(start),
            severity,
            code,
            message,
            from_type,
            to_type,
            castable,
            unwrap_optional,
            conversion_context,
        };
        if self.flow_target {
            self.flow_diagnostics.push(diagnostic);
        } else {
            self.analysis.diagnostics.push(diagnostic);
        }
    }

    fn report_conversion_expr(
        &mut self,
        expr: &Expr,
        message: String,
        from: TypeId,
        to: TypeId,
        conversion_context: crate::diagnostics::ConversionContext,
    ) {
        let castable = self.is_castable(from, to);
        let unwrap_optional = self.optional_unwrap_target(from, to);
        self.report_with_meta(
            expr.span(),
            "incompatible-types",
            message,
            1,
            Some(from),
            Some(to),
            castable,
            unwrap_optional,
            conversion_context,
        );
    }

    fn optional_unwrap_target(&mut self, from: TypeId, to: TypeId) -> bool {
        let ty::Ty::Class(class_ty) = ty::get(from) else {
            return false;
        };
        let is_optional = class_ty.name.as_ref() == "java.util.Optional"
            || (class_ty.name.as_ref() == "Optional"
                && self
                    .universe
                    .class_info(&class_ty.name)
                    .is_some_and(|info| info.package == "java.util"));
        if !is_optional {
            return false;
        }
        let Some(&element) = class_ty.args.first() else {
            return false;
        };
        !ty::is_unknown(element)
            && !ty::is_unknown(to)
            && self.universe.is_assignable(element, to, true)
    }

    pub(super) fn check_declarations(&mut self, unit: &CompilationUnit) {
        self.collect_annotation_defs(unit);
        match &unit.kind {
            java_lang::ast::CompilationUnitKind::Ordinary { type_decls, .. } => {
                for decl in type_decls {
                    self.check_type_decl(decl, None);
                }
            }
            java_lang::ast::CompilationUnitKind::Compact(compact) => {
                self.check_class_body_decls(&compact.members, "<compact>");
            }
            _ => {}
        }
        let sealed = self.collect_sealed_declarations(unit);
        for (sealed_key, permitted_names, span) in sealed {
            let permitted_keys: Vec<String> = permitted_names
                .iter()
                .map(|simple| {
                    let offset = sealed_key.rfind('.').map_or(0, |i| i + 1);
                    format!("{}{}", &sealed_key[..offset], simple)
                })
                .collect();
            let entries: Vec<(String, ClassInfo)> = self
                .universe
                .doc_classes
                .iter()
                .map(|(key, info)| (key.clone(), (**info).clone()))
                .collect();
            for permitted_name in &permitted_names {
                let permitted_key = format!(
                    "{}{}",
                    &sealed_key[..sealed_key.rfind('.').map_or(0, |i| i + 1)],
                    permitted_name
                );
                let found = entries
                    .iter()
                    .find(|(key, _)| key == &permitted_key)
                    .or_else(|| {
                        entries.iter().find(|(key, _)| {
                            key.ends_with(&format!(".{permitted_name}"))
                                && key.starts_with(
                                    &sealed_key[..sealed_key.rfind('.').map_or(0, |i| i + 1)],
                                )
                        })
                    });
                if let Some((permitted_key, _)) = found {
                    let permitted_ty = ty::class(permitted_key, Vec::new());
                    let is_subtype = self
                        .universe
                        .supertype_closure(permitted_ty)
                        .into_iter()
                        .any(|sup| {
                            ty::class_name(sup).is_some_and(|name| name.as_ref() == sealed_key)
                        });
                    if !is_subtype {
                        self.report_span(
                            span,
                            "invalid-permits",
                            format!(
                                "invalid permits clause: {} must extend sealed type {}",
                                permitted_name, sealed_key
                            ),
                        );
                    }
                }
            }
            for (key, info) in entries {
                if key == sealed_key {
                    continue;
                }
                let extends_sealed = info
                    .superclass
                    .and_then(ty::class_name)
                    .is_some_and(|name| name.as_ref() == sealed_key)
                    || info.interfaces.iter().any(|ty_id| {
                        ty::class_name(*ty_id).is_some_and(|n| n.as_ref() == sealed_key)
                    });
                if !extends_sealed {
                    continue;
                }
                if !permitted_keys.contains(&key)
                    && !permitted_names
                        .iter()
                        .any(|name| key.ends_with(&format!(".{name}")))
                {
                    let report_span = info.name_span.map(|(s, e)| Span::new(s, e)).unwrap_or(span);
                    self.report_span_original(
                        report_span,
                        "sealed-not-permitted",
                        format!("class is not allowed to extend sealed class {sealed_key}"),
                    );
                } else if info.kind != SymbolKind::Enum
                    && info.kind != SymbolKind::Record
                    && !info.is_final
                    && !info.is_sealed
                    && !info.is_non_sealed
                {
                    if let Some(name_span) = info.name_span {
                        let s = Span::new(name_span.0, name_span.1);
                        self.report_span_original(
                            s,
                            "sealed-subclass",
                            "sealed, non-sealed or final modifiers expected".to_owned(),
                        );
                    }
                }
            }
        }
        self.check_inheritance_cycles();
    }

    fn check_inheritance_cycles(&mut self) {
        let keys: Vec<String> = self.universe.doc_classes.keys().cloned().collect();
        let mut reported = false;
        for key in keys {
            let mut stack: Vec<(String, Vec<TypeId>)> = Vec::new();
            if let Some(info) = self.universe.doc_classes.get(&key).cloned() {
                let mut parents = Vec::new();
                if let Some(superclass) = info.superclass {
                    parents.push(superclass);
                }
                parents.extend(info.interfaces.iter().copied());
                stack.push((key.clone(), parents));
            }
            let mut visiting: HashSet<String> = HashSet::new();
            while let Some((current, parents)) = stack.pop() {
                if current == key && !visiting.is_empty() {
                    if let Some(info) = self.universe.doc_classes.get(&key).cloned()
                        && let Some((s, e)) = info.name_span
                    {
                        self.report_span_original(
                            Span::new(s, e),
                            "cyclic-inheritance",
                            format!("cyclic inheritance involving {}", info.name),
                        );
                        reported = true;
                    }
                    break;
                }
                if !visiting.insert(current.clone()) {
                    continue;
                }
                for parent in parents {
                    if let Some(name) = ty::class_name(parent) {
                        if name.as_ref() == key {
                            if let Some(info) = self.universe.doc_classes.get(&key).cloned()
                                && let Some((s, e)) = info.name_span
                            {
                                self.report_span_original(
                                    Span::new(s, e),
                                    "cyclic-inheritance",
                                    format!("cyclic inheritance involving {}", info.name),
                                );
                                reported = true;
                            }
                        } else if let Some(pinfo) =
                            self.universe.doc_classes.get(name.as_ref()).cloned()
                        {
                            let mut pparents = Vec::new();
                            if let Some(superclass) = pinfo.superclass {
                                pparents.push(superclass);
                            }
                            pparents.extend(pinfo.interfaces.iter().copied());
                            stack.push((name.to_string(), pparents));
                        }
                    }
                }
            }
            if reported {
                break;
            }
        }
    }

    fn collect_sealed_declarations(
        &self,
        unit: &CompilationUnit,
    ) -> Vec<(String, Vec<String>, Span)> {
        let mut out = Vec::new();
        match &unit.kind {
            java_lang::ast::CompilationUnitKind::Ordinary { type_decls, .. } => {
                for decl in type_decls {
                    collect_sealed_type(decl, None, &self.package, &mut out);
                }
            }
            _ => {}
        }
        out
    }

    fn check_type_decl(&mut self, decl: &TypeDecl, enclosing: Option<&str>) {
        let (key, name) = match decl {
            TypeDecl::Class(c) => (self.key_for(&c.name.name, enclosing), c.name.name.clone()),
            TypeDecl::Interface(i) => (self.key_for(&i.name.name, enclosing), i.name.name.clone()),
            TypeDecl::Enum(e) => (self.key_for(&e.name.name, enclosing), e.name.name.clone()),
            TypeDecl::Record(r) => (self.key_for(&r.name.name, enclosing), r.name.name.clone()),
            TypeDecl::AnnotationType(a) => {
                (self.key_for(&a.name.name, enclosing), a.name.name.clone())
            }
            TypeDecl::Empty(_) => return,
        };
        let info = self.class_info_for(&key);
        self.push_class(&key, &name, &info);
        match decl {
            TypeDecl::Class(c) => self.check_class(c, enclosing),
            TypeDecl::Interface(i) => self.check_interface(i, enclosing),
            TypeDecl::Enum(e) => self.check_enum(e, enclosing),
            TypeDecl::Record(r) => self.check_record(r, enclosing),
            TypeDecl::AnnotationType(a) => self.check_annotation_decl(a, enclosing),
            TypeDecl::Empty(_) => {}
        }
        self.pop_class();
    }

    fn key_for(&self, name: &str, enclosing: Option<&str>) -> String {
        if let Some(outer) = enclosing {
            format!("{outer}.{name}")
        } else if self.package.is_empty() {
            name.to_owned()
        } else {
            format!("{}.{}", self.package, name)
        }
    }

    fn check_type_parameters(&mut self, params: &Option<TypeParameters>, owner_name: &str) {
        let Some(params) = params else { return };
        let mut seen: HashSet<&str> = HashSet::new();
        for param in &params.params {
            let name = param.name.name.as_str();
            if !seen.insert(name) {
                self.report_span(
                    param.name.span(),
                    "duplicate-type-param",
                    format!("type variable {name} is already defined in {owner_name}"),
                );
            }
        }
        let mut graph: HashMap<&str, Vec<&str>> = HashMap::new();
        for param in &params.params {
            let mut out = Vec::new();
            if let Some(bound) = &param.bound {
                for path in std::iter::once(&bound.first).chain(bound.additional.iter()) {
                    if path.segments.len() == 1 {
                        out.push(path.segments[0].ident.name.as_str());
                    }
                }
            }
            graph.insert(param.name.name.as_str(), out);
        }
        for param in &params.params {
            let start = param.name.name.as_str();
            let mut stack: Vec<&str> = graph.get(start).cloned().unwrap_or_default();
            let mut visited: HashSet<&str> = HashSet::new();
            while let Some(current) = stack.pop() {
                if current == start {
                    self.report_span(
                        param.span,
                        "cyclic-inheritance",
                        format!("cyclic inheritance involving {start}"),
                    );
                    break;
                }
                if !visited.insert(current) {
                    continue;
                }
                if let Some(next) = graph.get(current) {
                    stack.extend(next.iter().copied());
                }
            }
        }
    }

    fn check_class(&mut self, class: &ClassDecl, enclosing: Option<&str>) {
        let key = self.key_for(&class.name.name, enclosing);
        let name_span = class.name.span();
        self.check_modifiers(&class.modifiers, "TYPE");
        if enclosing.is_none()
            && (has_private(&class.modifiers)
                || has_protected(&class.modifiers)
                || has_static(&class.modifiers))
        {
            self.report_span(
                class.name.span(),
                "modifier-not-allowed",
                "modifier not allowed here".to_owned(),
            );
        }
        if has_default(&class.modifiers) {
            self.report_span(
                name_span,
                "modifier-not-allowed",
                "modifier default not allowed here".to_owned(),
            );
        }
        if let Some(extends) = &class.extends_clause {
            self.check_header_type_ast(&extends.supertype);
        }
        if let Some(implements) = &class.implements_clause {
            for ty_ast in &implements.supertypes {
                self.check_header_type_ast(ty_ast);
            }
        }
        self.check_annotations(&class.modifiers, "TYPE");
        if has_non_sealed(&class.modifiers) {
            self.check_non_sealed_parent(&key, name_span);
        }
        if has_final(&class.modifiers) && has_abstract(&class.modifiers) {
            self.report_span(
                name_span,
                "illegal-modifiers",
                "illegal combination of modifiers: abstract and final".to_owned(),
            );
        }
        if has_final(&class.modifiers) && has_sealed(&class.modifiers) {
            self.report_span(
                name_span,
                "illegal-modifiers",
                "illegal combination of modifiers: sealed and final".to_owned(),
            );
        }
        if has_sealed(&class.modifiers)
            && class.permits_clause.is_none()
            && !self.has_doc_subtype(&key)
        {
            self.report_span(
                name_span,
                "sealed-permits",
                "sealed class or interface lacks the permits clause and no subclass in the same compilation unit"
                    .to_owned(),
            );
        }
        if let Some(permits) = &class.permits_clause
            && !has_sealed(&class.modifiers)
        {
            self.report_span(
                permits.permits_span,
                "invalid-permits",
                "invalid permits clause: class must be sealed".to_owned(),
            );
        }
        self.check_type_parameters(&class.type_params, &format!("class {}", class.name.name));
        let info = self.universe.doc_classes.get(&key).cloned();
        if let Some(info) = &info {
            if let Some(superclass) = info.superclass
                && let Some(name) = ty::class_name(superclass)
                && let Some(parent) = self.universe.class_info(&name)
            {
                if parent.kind == SymbolKind::Interface {
                    let span = class
                        .extends_clause
                        .as_ref()
                        .map_or(name_span, |c| c.extends_span);
                    self.report_span(
                        span,
                        "extends-interface",
                        "no interface expected here".to_owned(),
                    );
                }
                if parent.is_final || parent.kind == SymbolKind::Enum {
                    let span = class
                        .extends_clause
                        .as_ref()
                        .map_or(name_span, |c| c.extends_span);
                    self.report_span(
                        span,
                        "extends-final",
                        format!("cannot inherit from final {}", parent.name),
                    );
                }
                if class
                    .type_params
                    .as_ref()
                    .is_some_and(|params| !params.params.is_empty())
                {
                    let throwable = ty::class("java.lang.Throwable", Vec::new());
                    if self.universe.is_subtype(superclass, throwable) {
                        self.report_span(
                            class
                                .extends_clause
                                .as_ref()
                                .map_or(name_span, |c| c.extends_span),
                            "generic-throwable",
                            "a generic class may not extend java.lang.Throwable".to_owned(),
                        );
                    }
                }
            }
            for interface in &info.interfaces {
                if let Some(name) = ty::class_name(*interface)
                    && let Some(parent) = self.universe.class_info(&name)
                    && parent.kind != SymbolKind::Interface
                {
                    let span = class
                        .implements_clause
                        .as_ref()
                        .map_or(name_span, |c| c.implements_span);
                    self.report_span(
                        span,
                        "implements-class",
                        "interface expected here".to_owned(),
                    );
                }
            }
            self.check_override_methods(&key);
            self.check_abstract_implementation(&key, name_span);
            if !info.is_abstract {
                for member in &info.members {
                    if member.is_method()
                        && member.is_abstract
                        && let Some((s, e)) = member.name_span
                    {
                        self.report_span_original(
                            Span::new(s, e),
                            "abstract-in-concrete",
                            format!(
                                "{} is not abstract and does not override abstract method {}",
                                info.name, member.name
                            ),
                        );
                    }
                }
            }
        }
        if let Some(type_params) = &class.type_params {
            let vars: HashSet<String> = type_params
                .params
                .iter()
                .map(|p| p.name.name.clone())
                .collect();
            for member in &class.body.declarations {
                match member {
                    ClassBodyDecl::Field(field) if has_static(&field.modifiers) => {
                        if let Some(name) = type_ast_mentions_var(&field.ty, &vars) {
                            self.report_span(
                                field.span(),
                                "static-type-var",
                                format!(
                                    "non-static type variable {name} cannot be referenced from a static context"
                                ),
                            );
                        }
                    }
                    ClassBodyDecl::Method(method) if has_static(&method.modifiers) => {
                        let method_type_vars: HashSet<String> = method
                            .type_params
                            .as_ref()
                            .map(|params| {
                                params.params.iter().map(|p| p.name.name.clone()).collect()
                            })
                            .unwrap_or_default();
                        let vars: HashSet<String> = vars
                            .iter()
                            .filter(|name| !method_type_vars.contains(*name))
                            .cloned()
                            .collect();
                        let mut found = match &method.return_type {
                            MethodReturnType::Void(_) => None,
                            MethodReturnType::Type(ty_ast) => type_ast_mentions_var(ty_ast, &vars),
                        };
                        if found.is_none() {
                            for param in &method.params {
                                let ty_ast = match param {
                                    FormalParameter::Normal { ty, .. }
                                    | FormalParameter::VarArgs { ty, .. } => ty,
                                };
                                if let Some(name) = type_ast_mentions_var(ty_ast, &vars) {
                                    found = Some(name);
                                    break;
                                }
                            }
                        }
                        if let Some(name) = found {
                            self.report_span(
                                method.name.span(),
                                "static-type-var",
                                format!(
                                    "non-static type variable {name} cannot be referenced from a static context"
                                ),
                            );
                        }
                    }
                    _ => {}
                }
            }
        }
        if let Some(outer_key) = enclosing
            && let Some(outer_info) = self.universe.doc_classes.get(outer_key).cloned()
        {
            let nested_static =
                has_static(&class.modifiers) || !matches!(outer_info.kind, SymbolKind::Class);
            if nested_static {
                let own_vars: HashSet<String> = class
                    .type_params
                    .as_ref()
                    .map(|params| params.params.iter().map(|p| p.name.name.clone()).collect())
                    .unwrap_or_default();
                let outer_vars: HashSet<String> = outer_info
                    .type_params
                    .iter()
                    .map(|p| p.name.clone())
                    .filter(|name| !own_vars.contains(name))
                    .collect();
                if !outer_vars.is_empty() {
                    for member in &class.body.declarations {
                        match member {
                            ClassBodyDecl::Field(field) => {
                                if let Some(name) = type_ast_mentions_var(&field.ty, &outer_vars) {
                                    self.report_span(
                                        field.span(),
                                        "static-type-var",
                                        format!(
                                            "non-static type variable {name} cannot be referenced from a static context"
                                        ),
                                    );
                                }
                            }
                            ClassBodyDecl::Method(method) => {
                                let method_vars: HashSet<String> = method
                                    .type_params
                                    .as_ref()
                                    .map(|params| {
                                        params.params.iter().map(|p| p.name.name.clone()).collect()
                                    })
                                    .unwrap_or_default();
                                let method_outer_vars: HashSet<String> = outer_vars
                                    .iter()
                                    .filter(|n| !method_vars.contains(*n))
                                    .cloned()
                                    .collect();
                                let mut found = match &method.return_type {
                                    MethodReturnType::Void(_) => None,
                                    MethodReturnType::Type(ty) => {
                                        type_ast_mentions_var(ty, &method_outer_vars)
                                    }
                                };
                                if found.is_none() {
                                    for param in &method.params {
                                        let ty = match param {
                                            FormalParameter::Normal { ty, .. }
                                            | FormalParameter::VarArgs { ty, .. } => ty,
                                        };
                                        if let Some(name) =
                                            type_ast_mentions_var(ty, &method_outer_vars)
                                        {
                                            found = Some(name);
                                            break;
                                        }
                                    }
                                }
                                if let Some(name) = found {
                                    self.report_span(
                                        method.name.span(),
                                        "static-type-var",
                                        format!(
                                            "non-static type variable {name} cannot be referenced from a static context"
                                        ),
                                    );
                                }
                            }
                            _ => {}
                        }
                    }
                }
            }
        }
        let has_ctor = class
            .body
            .declarations
            .iter()
            .any(|d| matches!(d, ClassBodyDecl::Constructor(_)));
        if !has_ctor {
            self.check_implicit_super(&key, false, class.name.span());
        }
        self.check_field_forward_refs(&class.body.declarations);
        self.check_class_body_decls(&class.body.declarations, &key);
        self.check_duplicate_nested(&class.body.declarations);
    }

    fn check_duplicate_nested(&mut self, decls: &[ClassBodyDecl]) {
        let mut seen: HashSet<&str> = HashSet::new();
        for decl in decls {
            let (name, name_span) = match decl {
                ClassBodyDecl::Class(c) => (c.name.name.as_str(), c.name.span()),
                ClassBodyDecl::Interface(i) => (i.name.name.as_str(), i.name.span()),
                ClassBodyDecl::Enum(e) => (e.name.name.as_str(), e.name.span()),
                ClassBodyDecl::Record(r) => (r.name.name.as_str(), r.name.span()),
                ClassBodyDecl::AnnotationType(a) => (a.name.name.as_str(), a.name.span()),
                _ => continue,
            };
            if !seen.insert(name) {
                self.report_span(
                    name_span,
                    "duplicate-type",
                    format!("class {name} is already defined"),
                );
            }
        }
    }

    fn check_interface(&mut self, interface: &InterfaceDecl, enclosing: Option<&str>) {
        let name_span = interface.name.span();
        self.check_modifiers(&interface.modifiers, "TYPE");
        if enclosing.is_none()
            && (has_private(&interface.modifiers)
                || has_protected(&interface.modifiers)
                || has_static(&interface.modifiers))
        {
            self.report_span(
                interface.name.span(),
                "modifier-not-allowed",
                "modifier not allowed here".to_owned(),
            );
        }
        if has_default(&interface.modifiers) {
            self.report_span(
                name_span,
                "modifier-not-allowed",
                "modifier default not allowed here".to_owned(),
            );
        }
        if let Some(extends) = &interface.extends_clause {
            for ty_ast in &extends.supertypes {
                self.check_header_type_ast(ty_ast);
            }
        }
        self.check_annotations(&interface.modifiers, "TYPE");
        self.check_type_parameters(
            &interface.type_params,
            &format!("interface {}", interface.name.name),
        );
        let key = self.key_for(&interface.name.name, enclosing);
        if has_final(&interface.modifiers) {
            self.report_span(
                name_span,
                "illegal-modifiers",
                "illegal combination of modifiers: final and interface".to_owned(),
            );
        }
        if has_non_sealed(&interface.modifiers) {
            self.check_non_sealed_parent(&key, name_span);
        }
        if has_sealed(&interface.modifiers)
            && interface.permits_clause.is_none()
            && !self.has_doc_subtype(&key)
        {
            self.report_span(
                name_span,
                "sealed-permits",
                "sealed class or interface lacks the permits clause and no subclass in the same compilation unit"
                    .to_owned(),
            );
        }
        if let Some(info) = self.universe.doc_classes.get(&key).cloned() {
            for interface_ty in &info.interfaces {
                if let Some(name) = ty::class_name(*interface_ty)
                    && let Some(parent) = self.universe.class_info(&name)
                    && parent.kind != SymbolKind::Interface
                {
                    let span = interface
                        .extends_clause
                        .as_ref()
                        .map_or(name_span, |c| c.extends_span);
                    self.report_span(
                        span,
                        "interface-extends-class",
                        "interface expected here".to_owned(),
                    );
                }
            }
            if has_annotation(&interface.modifiers, "FunctionalInterface") {
                let abstract_count = self.functional_abstract_count(&key);
                if abstract_count != 1 {
                    let span = annotation_span(&interface.modifiers, "FunctionalInterface")
                        .unwrap_or(name_span);
                    self.report_span(
                        span,
                        "functional-interface",
                        "Unexpected @FunctionalInterface annotation".to_owned(),
                    );
                }
            }
            self.check_override_methods(&key);
        }
        for member in &interface.body.members {
            match member {
                InterfaceMemberDecl::Method(method) => {
                    self.check_method_decl(method, &key, &interface.name.name, true, true);
                }
                InterfaceMemberDecl::Field(field) => self.check_field_decl(field, true),
                InterfaceMemberDecl::Class(c) => {
                    self.check_type_decl(&TypeDecl::Class(c.clone()), Some(&key))
                }
                InterfaceMemberDecl::Interface(i) => {
                    self.check_type_decl(&TypeDecl::Interface(i.clone()), Some(&key))
                }
                InterfaceMemberDecl::Enum(e) => {
                    self.check_type_decl(&TypeDecl::Enum(e.clone()), Some(&key))
                }
                InterfaceMemberDecl::Record(r) => {
                    self.check_type_decl(&TypeDecl::Record(r.clone()), Some(&key))
                }
                InterfaceMemberDecl::AnnotationInterface(a) => {
                    self.check_type_decl(&TypeDecl::AnnotationType(a.clone()), Some(&key))
                }
                _ => {}
            }
        }
        self.check_duplicate_nested_interface(&interface.body.members);
    }

    fn check_duplicate_nested_interface(&mut self, members: &[InterfaceMemberDecl]) {
        let mut seen: HashSet<&str> = HashSet::new();
        for member in members {
            let (name, span) = match member {
                InterfaceMemberDecl::Class(c) => (c.name.name.as_str(), c.name.span()),
                InterfaceMemberDecl::Interface(i) => (i.name.name.as_str(), i.name.span()),
                InterfaceMemberDecl::Enum(e) => (e.name.name.as_str(), e.name.span()),
                InterfaceMemberDecl::Record(r) => (r.name.name.as_str(), r.name.span()),
                InterfaceMemberDecl::AnnotationInterface(a) => {
                    (a.name.name.as_str(), a.name.span())
                }
                _ => continue,
            };
            if !seen.insert(name) {
                self.report_span(
                    span,
                    "duplicate-type",
                    format!("class {name} is already defined"),
                );
            }
        }
    }

    fn check_enum(&mut self, e: &EnumDecl, enclosing: Option<&str>) {
        let name_span = e.name.span();
        self.check_modifiers(&e.modifiers, "TYPE");
        if enclosing.is_none()
            && (has_private(&e.modifiers)
                || has_protected(&e.modifiers)
                || has_static(&e.modifiers))
        {
            self.report_span(
                e.name.span(),
                "modifier-not-allowed",
                "modifier not allowed here".to_owned(),
            );
        }
        if has_abstract(&e.modifiers) || has_final(&e.modifiers) {
            self.report_span(
                e.name.span(),
                "modifier-not-allowed",
                "modifier not allowed here".to_owned(),
            );
        }
        if has_default(&e.modifiers) {
            self.report_span(
                name_span,
                "modifier-not-allowed",
                "modifier default not allowed here".to_owned(),
            );
        }
        self.check_annotations(&e.modifiers, "TYPE");
        let key = self.key_for(&e.name.name, enclosing);
        self.enum_constants.insert(
            key.clone(),
            e.body
                .constants
                .iter()
                .map(|constant| constant.name.name.clone())
                .collect(),
        );
        if let Some(implements) = &e.implements_clause {
            for ty_ast in &implements.supertypes {
                self.check_header_type_ast(ty_ast);
            }
        }
        let info = self.universe.doc_classes.get(&key).cloned();
        if let Some(info) = &info {
            for interface_ty in &info.interfaces {
                if let Some(name) = ty::class_name(*interface_ty)
                    && let Some(parent) = self.universe.class_info(&name)
                    && parent.kind != SymbolKind::Interface
                {
                    let span = e
                        .implements_clause
                        .as_ref()
                        .map_or(name_span, |c| c.implements_span);
                    self.report_span(
                        span,
                        "implements-class",
                        "interface expected here".to_owned(),
                    );
                }
            }
            self.check_override_methods(&key);
            if e.body
                .constants
                .iter()
                .any(|constant| constant.body.is_none())
            {
                self.check_abstract_implementation(&key, name_span);
            }
            let has_abstract = info.members.iter().any(|m| m.is_method() && m.is_abstract);
            if has_abstract
                && !e.body.constants.is_empty()
                && e.body.constants.iter().any(|c| c.body.is_none())
            {
                self.report_span(
                    name_span,
                    "abstract-missing",
                    format!(
                        "{} is not abstract and does not override abstract method",
                        info.name
                    ),
                );
            } else if !e.body.constants.is_empty()
                && e.body.constants.iter().all(|c| c.body.is_some())
            {
                // Each constant body is checked independently by the
                // abstract-method checker when the body is analysed.
            } else if has_abstract && e.body.constants.is_empty() {
                self.report_span(
                    name_span,
                    "abstract-missing",
                    format!(
                        "{} is not abstract and does not override abstract method",
                        info.name
                    ),
                );
            }
        }
        let mut seen: HashSet<&str> = HashSet::new();
        for constant in &e.body.constants {
            if !seen.insert(constant.name.name.as_str()) {
                self.report_span(
                    constant.name.span(),
                    "duplicate-enum-constant",
                    format!("variable {} is already defined", constant.name.name),
                );
            }
            self.check_enum_constant_args(&key, &constant.args, constant.name.span());
            for annotation in &constant.annotations {
                let _ = annotation;
            }
            if let Some(body) = &constant.body {
                self.check_class_body_decls(
                    &body.declarations,
                    &format!("{key}.{}", constant.name.name),
                );
            }
        }
        self.check_class_body_decls(&e.body.members, &key);
        self.check_duplicate_nested(&e.body.members);
    }

    fn check_enum_constant_args(&mut self, key: &str, args: &[Expr], enum_span: Span) {
        let Some(info) = self.universe.class_info(key) else {
            return;
        };
        let constructors: Vec<_> = info.members.iter().filter(|m| m.is_constructor()).collect();
        if constructors.is_empty() {
            return;
        }
        let arities_ok = constructors.iter().any(|ctor| {
            if ctor.is_varargs {
                args.len() >= ctor.params.len().saturating_sub(1)
            } else {
                args.len() == ctor.params.len()
            }
        });
        if !arities_ok {
            self.report_span(
                enum_span,
                "no-suitable-constructor",
                format!("constructor {} cannot be applied to given types", info.name),
            );
        }
    }

    fn check_record(&mut self, r: &RecordDecl, enclosing: Option<&str>) {
        self.check_modifiers(&r.modifiers, "TYPE");
        if enclosing.is_none()
            && (has_private(&r.modifiers)
                || has_protected(&r.modifiers)
                || has_static(&r.modifiers))
        {
            self.report_span(
                r.name.span(),
                "modifier-not-allowed",
                "modifier not allowed here".to_owned(),
            );
        }
        if has_default(&r.modifiers) {
            self.report_span(
                r.name.span(),
                "modifier-not-allowed",
                "modifier default not allowed here".to_owned(),
            );
        }
        self.check_annotations(&r.modifiers, "TYPE");
        let key = self.key_for(&r.name.name, enclosing);
        if has_abstract(&r.modifiers) {
            self.report_span(
                r.name.span(),
                "illegal-modifiers",
                "illegal combination of modifiers: abstract record".to_owned(),
            );
        }
        if let Some(implements) = &r.implements_clause {
            for ty_ast in &implements.supertypes {
                self.check_header_type_ast(ty_ast);
            }
        }
        self.check_type_parameters(&r.type_params, &format!("record {}", r.name.name));
        let mut seen: HashSet<String> = HashSet::new();
        let mut component_types: Vec<TypeId> = Vec::new();
        let mut component_names: Vec<String> = Vec::new();
        let ctx = self.parse_ctx();
        let vars = self.current_type_vars();
        for component in &r.components.components {
            let (name, span, ty_id) = match component {
                RecordComponent::Normal { ty, name, .. } => {
                    self.check_type_ast(ty);
                    (
                        name.name.clone(),
                        name.span(),
                        self.ast_type_ctx(ty, &ctx, &vars),
                    )
                }
                RecordComponent::VarArgs { ty, name, .. } => {
                    self.check_type_ast(ty);
                    (
                        name.name.clone(),
                        name.span(),
                        ty::array(self.ast_type_ctx(ty, &ctx, &vars)),
                    )
                }
            };
            component_types.push(ty_id);
            component_names.push(name.clone());
            if !seen.insert(name.clone()) {
                self.report_span(
                    span,
                    "duplicate-record-component",
                    format!("variable {name} is already defined"),
                );
            }
        }
        let info = self.universe.doc_classes.get(&key).cloned();
        if info.is_some() {
            self.check_override_methods(&key);
            let name_span = r.name.span();
            self.check_abstract_implementation(&key, name_span);
        }
        for member in &r.body.members {
            match member {
                RecordBodyDecl::Field(field) => {
                    if !has_static(&field.modifiers) {
                        for declarator in &field.declarators {
                            if let Some(name) = &declarator.name {
                                self.report_span(
                                    name.span(),
                                    "record-instance-field",
                                    "field declaration must be static".to_owned(),
                                );
                            }
                        }
                    }
                    self.check_field_decl(field, false);
                }
                RecordBodyDecl::Method(method) => {
                    if let Some(index) = component_names
                        .iter()
                        .position(|name| name == &method.name.name)
                        && method.params.is_empty()
                    {
                        if has_static(&method.modifiers) {
                            self.report_span(
                                method.name.span(),
                                "invalid-accessor",
                                format!("invalid accessor method in record {}", r.name.name),
                            );
                        }
                        if let MethodReturnType::Type(return_ast) = &method.return_type {
                            let ret = self.ast_type_ctx(return_ast, &ctx, &vars);
                            let component = component_types[index];
                            if !self.universe.is_subtype(ret, component)
                                || !self.universe.is_subtype(component, ret)
                            {
                                self.report_span(
                                    method.name.span(),
                                    "invalid-accessor",
                                    format!(
                                        "invalid accessor method in record {}: return type must match component",
                                        r.name.name
                                    ),
                                );
                            }
                        }
                    }
                    self.check_method_decl(method, &key, &r.name.name, false, false);
                }
                RecordBodyDecl::Constructor(constructor) => {
                    let is_canonical = constructor.params.len() == component_types.len()
                        && constructor.params.iter().zip(component_types.iter()).all(
                            |(param, component)| {
                                let param_ty = match param {
                                    FormalParameter::Normal { ty, .. } => {
                                        self.ast_type_ctx(ty, &ctx, &vars)
                                    }
                                    FormalParameter::VarArgs { ty, .. } => {
                                        ty::array(self.ast_type_ctx(ty, &ctx, &vars))
                                    }
                                };
                                self.universe.is_subtype(param_ty, *component)
                                    && self.universe.is_subtype(*component, param_ty)
                            },
                        );
                    if !is_canonical
                        && !matches!(
                            constructor.body.explicit_constructor_call,
                            Some(java_lang::ast::ExplicitConstructorCall::This { .. })
                        )
                    {
                        self.report_span(
                            constructor.name.span(),
                            "record-constructor",
                            format!(
                                "constructor is not canonical, so it must invoke another constructor of class {}",
                                r.name.name
                            ),
                        );
                    }
                    let _ = (&component_names, is_canonical);
                    self.check_constructor_decl(constructor, &key, false);
                }
                RecordBodyDecl::Class(c) => {
                    self.check_type_decl(&TypeDecl::Class(c.clone()), Some(&key))
                }
                RecordBodyDecl::Interface(i) => {
                    self.check_type_decl(&TypeDecl::Interface(i.clone()), Some(&key))
                }
                RecordBodyDecl::Enum(e) => {
                    self.check_type_decl(&TypeDecl::Enum(e.clone()), Some(&key))
                }
                RecordBodyDecl::Record(inner) => {
                    self.check_type_decl(&TypeDecl::Record(inner.clone()), Some(&key))
                }
                RecordBodyDecl::InstanceInit(init) => {
                    self.report_span(
                        init.block.span(),
                        "record-init",
                        "instance initializer is not allowed in record".to_owned(),
                    );
                }
                _ => {}
            }
        }
    }

    fn check_annotation_decl(&mut self, a: &AnnotationInterfaceDecl, enclosing: Option<&str>) {
        self.check_annotations(&a.modifiers, "ANNOTATION_TYPE");
        let key = self.key_for(&a.name.name, enclosing);
        let ctx = self.parse_ctx();
        let vars = self.current_type_vars();
        for member in &a.body.members {
            if let java_lang::ast::AnnotationInterfaceMember::Element(element) = member {
                let ty_id = self.ast_type_ctx(&element.ty, &ctx, &vars);
                if !ty::is_unknown(ty_id) && !self.valid_annotation_element_type(ty_id) {
                    let text = Self::type_text(ty_id);
                    self.report_span(
                        element.ty.span(),
                        "annotation-element-type",
                        format!("invalid annotation element type: {text}"),
                    );
                }
                if let Some((_, value)) = &element.default_value {
                    self.check_annotation_value(&a.name.name, ty_id, value);
                }
            }
        }
        for member in &a.body.members {
            match member {
                AnnotationInterfaceMember::Class(c) => {
                    self.check_type_decl(&TypeDecl::Class(c.clone()), Some(&key))
                }
                AnnotationInterfaceMember::Interface(i) => {
                    self.check_type_decl(&TypeDecl::Interface(i.clone()), Some(&key))
                }
                AnnotationInterfaceMember::Enum(e) => {
                    self.check_type_decl(&TypeDecl::Enum(e.clone()), Some(&key))
                }
                AnnotationInterfaceMember::Record(r) => {
                    self.check_type_decl(&TypeDecl::Record(r.clone()), Some(&key))
                }
                AnnotationInterfaceMember::AnnotationInterface(inner) => {
                    self.check_type_decl(&TypeDecl::AnnotationType(inner.clone()), Some(&key))
                }
                AnnotationInterfaceMember::Field(field) => self.check_field_decl(field, true),
                _ => {}
            }
        }
    }

    fn check_class_body_decls(&mut self, decls: &[ClassBodyDecl], owner_key: &str) {
        let owner_name = owner_key.rsplit('.').next().unwrap_or(owner_key).to_owned();
        let owner_abstract = self
            .universe
            .doc_classes
            .get(owner_key)
            .is_some_and(|info| info.is_abstract || info.kind == SymbolKind::Enum);
        let mut fields: HashSet<&str> = HashSet::new();
        let mut methods: HashSet<(bool, String, Vec<String>)> = HashSet::new();
        for decl in decls {
            match decl {
                ClassBodyDecl::Field(field) => {
                    for declarator in &field.declarators {
                        if let Some(name) = &declarator.name
                            && !fields.insert(name.name.as_str())
                        {
                            self.report_span(
                                name.span(),
                                "duplicate-field",
                                format!("variable {} is already defined", name.name),
                            );
                        }
                    }
                    self.check_field_decl(field, false);
                }
                ClassBodyDecl::Method(method) => {
                    if let Some(params) = self.method_duplicate_key(method) {
                        let mut key = params;
                        key.sort();
                        if !methods.insert((false, method.name.name.clone(), key)) {
                            self.report_span(
                                method.name.span(),
                                "duplicate-method",
                                format!("method {} is already defined", method.name.name),
                            );
                        }
                    }
                    self.check_method_decl(method, owner_key, &owner_name, false, owner_abstract);
                }
                ClassBodyDecl::Constructor(constructor) => {
                    let mut key = self
                        .constructor_duplicate_key(constructor)
                        .unwrap_or_default();
                    key.sort();
                    if !methods.insert((true, constructor.name.name.clone(), key)) {
                        self.report_span(
                            constructor.name.span(),
                            "duplicate-constructor",
                            format!("constructor {} is already defined", constructor.name.name),
                        );
                    }
                    self.check_constructor_decl(constructor, owner_key, false);
                }
                ClassBodyDecl::Class(c) => {
                    self.check_type_decl(&TypeDecl::Class(c.clone()), Some(owner_key))
                }
                ClassBodyDecl::Interface(i) => {
                    self.check_type_decl(&TypeDecl::Interface(i.clone()), Some(owner_key))
                }
                ClassBodyDecl::Enum(e) => {
                    self.check_type_decl(&TypeDecl::Enum(e.clone()), Some(owner_key))
                }
                ClassBodyDecl::Record(r) => {
                    self.check_type_decl(&TypeDecl::Record(r.clone()), Some(owner_key))
                }
                ClassBodyDecl::AnnotationType(a) => {
                    self.check_type_decl(&TypeDecl::AnnotationType(a.clone()), Some(owner_key))
                }
                ClassBodyDecl::StaticInit(_) => {}
                ClassBodyDecl::InstanceInit(_) => {}
                ClassBodyDecl::Empty(_) => {}
            }
        }
    }

    fn method_duplicate_key(&mut self, method: &MethodDecl) -> Option<Vec<String>> {
        let ctx = self.parse_ctx();
        let vars = self.current_type_vars();
        let mut params = Vec::new();
        for param in &method.params {
            let ty_id = match param {
                FormalParameter::Normal { ty, .. } => self.ast_type_ctx(ty, &ctx, &vars),
                FormalParameter::VarArgs { ty, .. } => {
                    ty::array(self.ast_type_ctx(ty, &ctx, &vars))
                }
            };
            params.push(ty::erased_name(ty_id));
        }
        Some(params)
    }

    fn constructor_duplicate_key(&mut self, constructor: &ConstructorDecl) -> Option<Vec<String>> {
        let ctx = self.parse_ctx();
        let vars = self.current_type_vars();
        let mut params = Vec::new();
        for param in &constructor.params {
            let ty_id = match param {
                FormalParameter::Normal { ty, .. } => self.ast_type_ctx(ty, &ctx, &vars),
                FormalParameter::VarArgs { ty, .. } => {
                    ty::array(self.ast_type_ctx(ty, &ctx, &vars))
                }
            };
            params.push(ty::erased_name(ty_id));
        }
        Some(params)
    }

    pub(super) fn check_annotations(&mut self, modifiers: &[Modifier], target: &str) {
        let mut seen_annotations: HashSet<String> = HashSet::new();
        for modifier in modifiers {
            let Modifier::Annotation(annotation) = modifier else {
                continue;
            };
            let simple = annotation.path().last_ident().name.clone();
            let full_name = annotation_name(annotation);
            let builtin_non_repeatable = matches!(
                simple.as_str(),
                "Deprecated"
                    | "Override"
                    | "FunctionalInterface"
                    | "SafeVarargs"
                    | "SuppressWarnings"
            ) && !self.imports.iter().any(|import| {
                !import.is_static
                    && !import.is_wildcard
                    && import.simple_name == simple
                    && import.path != format!("java.lang.{simple}")
            });
            let duplicate_is_error = (self.annotation_types.contains_key(&simple)
                || builtin_non_repeatable)
                && !self.repeatable_annotations.contains(&simple);
            if duplicate_is_error && !seen_annotations.insert(full_name.clone()) {
                self.report_span(
                    annotation.span(),
                    "duplicate-annotation",
                    format!("duplicate annotation @{simple}"),
                );
            } else {
                seen_annotations.insert(full_name.clone());
            }
            if let Some(allowed) = self.annotation_targets.get(&simple).cloned()
                && !allowed.is_empty()
                && !allowed.contains(target)
                && !allowed.contains("TYPE_USE")
                && !(target == "ANNOTATION_TYPE" && allowed.contains("TYPE"))
            {
                self.report_span(
                    annotation.span(),
                    "annotation-target",
                    format!("annotation @{simple} is not applicable to this kind of declaration"),
                );
            }
            let builtin_target_ok = match simple.as_str() {
                "Override" => target == "METHOD",
                "FunctionalInterface" => target == "TYPE",
                "SafeVarargs" => target == "METHOD" || target == "CONSTRUCTOR",
                _ => true,
            };
            if !builtin_target_ok {
                self.report_span(
                    annotation.span(),
                    "annotation-target",
                    format!("annotation @{simple} is not applicable to this kind of declaration"),
                );
            }
            let Some(elements) = self.annotation_types.get(&simple).cloned() else {
                continue;
            };
            match annotation {
                Annotation::Marker { .. } => {
                    for (element_name, _expected, has_default) in &elements {
                        if !has_default {
                            self.report_span(
                                annotation.span(),
                                "annotation-element",
                                format!(
                                    "annotation @{simple} is missing value for required element {element_name}"
                                ),
                            );
                        }
                    }
                }
                Annotation::SingleElement { value, .. } => {
                    let expected = elements
                        .iter()
                        .find(|(name, _, _)| name == "value")
                        .map(|(_, ty_id, _)| *ty_id);
                    if let Some(expected) = expected {
                        self.check_annotation_value(&simple, expected, value);
                    } else {
                        self.report_span(
                            value.span(),
                            "annotation-element",
                            format!("unknown element 'value' in annotation @{simple}"),
                        );
                    }
                }
                Annotation::Normal { pairs, .. } => {
                    let mut seen = HashSet::new();
                    for pair in pairs {
                        let key = pair.key.name.clone();
                        if !seen.insert(key.clone()) {
                            self.report_span(
                                pair.key.span(),
                                "annotation-element",
                                format!("duplicate annotation element '{key}'"),
                            );
                        }
                        if let Some((_, expected, _)) =
                            elements.iter().find(|(name, _, _)| name == &key)
                        {
                            let expected = *expected;
                            self.check_annotation_value(&simple, expected, &pair.value);
                        } else {
                            self.report_span(
                                pair.key.span(),
                                "annotation-element",
                                format!("unknown element '{key}' in annotation @{simple}"),
                            );
                        }
                    }
                    for (name, _expected, has_default) in &elements {
                        if !has_default && !seen.contains(name) {
                            self.report_span(
                                annotation.span(),
                                "annotation-element",
                                format!(
                                    "annotation @{simple} is missing value for required element {name}"
                                ),
                            );
                        }
                    }
                }
            }
        }
    }

    fn check_annotation_value(
        &mut self,
        annotation: &str,
        expected: TypeId,
        value: &java_lang::ast::ElementValue,
    ) {
        match value {
            java_lang::ast::ElementValue::Expr(expr) => {
                let Some(actual) = annotation_expr_type(expr) else {
                    return;
                };
                if ty::is_unknown(expected) || ty::is_unknown(actual) {
                    return;
                }
                if !self.is_assignable_value(Some(expr), actual, expected) {
                    let message = self.conversion_message(actual, expected);
                    self.report_span(
                        expr.span(),
                        "incompatible-types",
                        format!("{message} (annotation @{annotation})"),
                    );
                }
            }
            java_lang::ast::ElementValue::Array { values, .. } => {
                if let Some(element) = ty::array_element(expected) {
                    for item in values {
                        self.check_annotation_value(annotation, element, item);
                    }
                } else if !values.is_empty() {
                    self.report_span(
                        value.span(),
                        "incompatible-types",
                        format!(
                            "incompatible types: array cannot be converted to {}",
                            Self::type_text(expected)
                        ),
                    );
                }
            }
            java_lang::ast::ElementValue::Annotation(_) => {}
        }
    }

    fn collect_annotation_defs(&mut self, unit: &CompilationUnit) {
        fn walk(engine: &mut Engine<'_>, decl: &TypeDecl) {
            match decl {
                TypeDecl::AnnotationType(a) => {
                    let mut elements = Vec::new();
                    for member in &a.body.members {
                        if let java_lang::ast::AnnotationInterfaceMember::Element(element) = member
                        {
                            let mut ty_id = engine.resolve_ast_type_simple(&element.ty);
                            for _ in 0..element.dims.len() {
                                ty_id = ty::array(ty_id);
                            }
                            elements.push((
                                element.name.name.clone(),
                                ty_id,
                                element.default_value.is_some(),
                            ));
                        }
                    }
                    engine
                        .annotation_types
                        .insert(a.name.name.clone(), elements);
                    if a.modifiers.iter().any(|modifier| {
                        matches!(
                            modifier,
                            Modifier::Annotation(annotation)
                                if annotation.path().last_ident().name == "Repeatable"
                        )
                    }) {
                        engine.repeatable_annotations.insert(a.name.name.clone());
                    }
                    for modifier in &a.modifiers {
                        if let Modifier::Annotation(annotation) = modifier
                            && annotation.path().last_ident().name == "Target"
                        {
                            let mut targets = HashSet::new();
                            let add_value =
                                |value: &java_lang::ast::ElementValue,
                                 targets: &mut HashSet<String>| {
                                    match value {
                                        java_lang::ast::ElementValue::Expr(Expr::Ident(ident)) => {
                                            targets.insert(ident.name.clone());
                                        }
                                        java_lang::ast::ElementValue::Expr(Expr::FieldAccess(
                                            access,
                                        )) => {
                                            targets.insert(access.field.name.clone());
                                        }
                                        java_lang::ast::ElementValue::Array { values, .. } => {
                                            for item in values {
                                                match item {
                                                    java_lang::ast::ElementValue::Expr(
                                                        Expr::Ident(ident),
                                                    ) => {
                                                        targets.insert(ident.name.clone());
                                                    }
                                                    java_lang::ast::ElementValue::Expr(
                                                        Expr::FieldAccess(access),
                                                    ) => {
                                                        targets.insert(access.field.name.clone());
                                                    }
                                                    _ => {}
                                                }
                                            }
                                        }
                                        _ => {}
                                    }
                                };
                            match annotation {
                                Annotation::SingleElement { value, .. } => {
                                    add_value(value, &mut targets);
                                }
                                Annotation::Normal { pairs, .. } => {
                                    for pair in pairs {
                                        add_value(&pair.value, &mut targets);
                                    }
                                }
                                Annotation::Marker { .. } => {}
                            }
                            if !targets.is_empty() {
                                engine
                                    .annotation_targets
                                    .insert(a.name.name.clone(), targets);
                            }
                        }
                    }
                    for member in &a.body.members {
                        match member {
                            java_lang::ast::AnnotationInterfaceMember::Class(c) => {
                                walk(engine, &TypeDecl::Class(c.clone()))
                            }
                            java_lang::ast::AnnotationInterfaceMember::Interface(i) => {
                                walk(engine, &TypeDecl::Interface(i.clone()))
                            }
                            java_lang::ast::AnnotationInterfaceMember::Enum(e) => {
                                walk(engine, &TypeDecl::Enum(e.clone()))
                            }
                            java_lang::ast::AnnotationInterfaceMember::Record(r) => {
                                walk(engine, &TypeDecl::Record(r.clone()))
                            }
                            java_lang::ast::AnnotationInterfaceMember::AnnotationInterface(
                                inner,
                            ) => walk(engine, &TypeDecl::AnnotationType(inner.clone())),
                            _ => {}
                        }
                    }
                }
                TypeDecl::Class(c) => {
                    for member in &c.body.declarations {
                        match member {
                            ClassBodyDecl::Class(inner) => {
                                walk(engine, &TypeDecl::Class(inner.clone()))
                            }
                            ClassBodyDecl::Interface(inner) => {
                                walk(engine, &TypeDecl::Interface(inner.clone()))
                            }
                            ClassBodyDecl::Enum(inner) => {
                                walk(engine, &TypeDecl::Enum(inner.clone()))
                            }
                            ClassBodyDecl::Record(inner) => {
                                walk(engine, &TypeDecl::Record(inner.clone()))
                            }
                            ClassBodyDecl::AnnotationType(inner) => {
                                walk(engine, &TypeDecl::AnnotationType(inner.clone()))
                            }
                            _ => {}
                        }
                    }
                }
                TypeDecl::Interface(i) => {
                    for member in &i.body.members {
                        match member {
                            InterfaceMemberDecl::Class(inner) => {
                                walk(engine, &TypeDecl::Class(inner.clone()))
                            }
                            InterfaceMemberDecl::Interface(inner) => {
                                walk(engine, &TypeDecl::Interface(inner.clone()))
                            }
                            InterfaceMemberDecl::Enum(inner) => {
                                walk(engine, &TypeDecl::Enum(inner.clone()))
                            }
                            InterfaceMemberDecl::Record(inner) => {
                                walk(engine, &TypeDecl::Record(inner.clone()))
                            }
                            InterfaceMemberDecl::AnnotationInterface(inner) => {
                                walk(engine, &TypeDecl::AnnotationType(inner.clone()))
                            }
                            _ => {}
                        }
                    }
                }
                TypeDecl::Enum(e) => {
                    for member in &e.body.members {
                        match member {
                            ClassBodyDecl::Class(inner) => {
                                walk(engine, &TypeDecl::Class(inner.clone()))
                            }
                            ClassBodyDecl::Interface(inner) => {
                                walk(engine, &TypeDecl::Interface(inner.clone()))
                            }
                            ClassBodyDecl::Enum(inner) => {
                                walk(engine, &TypeDecl::Enum(inner.clone()))
                            }
                            ClassBodyDecl::Record(inner) => {
                                walk(engine, &TypeDecl::Record(inner.clone()))
                            }
                            ClassBodyDecl::AnnotationType(inner) => {
                                walk(engine, &TypeDecl::AnnotationType(inner.clone()))
                            }
                            _ => {}
                        }
                    }
                }
                TypeDecl::Record(r) => {
                    for member in &r.body.members {
                        match member {
                            RecordBodyDecl::Class(inner) => {
                                walk(engine, &TypeDecl::Class(inner.clone()))
                            }
                            RecordBodyDecl::Interface(inner) => {
                                walk(engine, &TypeDecl::Interface(inner.clone()))
                            }
                            RecordBodyDecl::Enum(inner) => {
                                walk(engine, &TypeDecl::Enum(inner.clone()))
                            }
                            RecordBodyDecl::Record(inner) => {
                                walk(engine, &TypeDecl::Record(inner.clone()))
                            }
                            _ => {}
                        }
                    }
                }
                _ => {}
            }
        }
        match &unit.kind {
            java_lang::ast::CompilationUnitKind::Ordinary { type_decls, .. } => {
                for decl in type_decls {
                    walk(self, decl);
                }
            }
            _ => {}
        }
    }

    pub(super) fn flow_method_decl(&mut self, method: &MethodDecl) {
        if let Some(body) = &method.body {
            self.flow_method(&method.name, &method.return_type, body, &method.modifiers);
        }
    }

    pub(super) fn flow_constructor_body(&mut self, body: &java_lang::ast::ConstructorBody) {
        let ctx = FlowCtx::default();
        self.flow_block(&body.as_block(), &ctx);
    }

    pub(super) fn flow_block_decl(&mut self, block: &Block) {
        let ctx = FlowCtx::default();
        self.flow_block(block, &ctx);
    }

    fn flow_type_decl(&mut self, decl: &TypeDecl) {
        match decl {
            TypeDecl::Class(c) => {
                for member in &c.body.declarations {
                    self.flow_class_body_decl(member);
                }
            }
            TypeDecl::Interface(i) => {
                for member in &i.body.members {
                    match member {
                        InterfaceMemberDecl::Method(method) => {
                            if let Some(body) = &method.body {
                                self.flow_method(
                                    &method.name,
                                    &method.return_type,
                                    body,
                                    &method.modifiers,
                                );
                            }
                        }
                        InterfaceMemberDecl::Class(c) => {
                            self.flow_type_decl(&TypeDecl::Class(c.clone()))
                        }
                        InterfaceMemberDecl::Interface(i) => {
                            self.flow_type_decl(&TypeDecl::Interface(i.clone()))
                        }
                        InterfaceMemberDecl::Enum(e) => {
                            self.flow_type_decl(&TypeDecl::Enum(e.clone()))
                        }
                        InterfaceMemberDecl::Record(r) => {
                            self.flow_type_decl(&TypeDecl::Record(r.clone()))
                        }
                        InterfaceMemberDecl::AnnotationInterface(a) => {
                            self.flow_type_decl(&TypeDecl::AnnotationType(a.clone()))
                        }
                        _ => {}
                    }
                }
            }
            TypeDecl::Enum(e) => {
                for member in &e.body.members {
                    self.flow_class_body_decl(member);
                }
                for constant in &e.body.constants {
                    if let Some(body) = &constant.body {
                        for member in &body.declarations {
                            self.flow_class_body_decl(member);
                        }
                    }
                }
            }
            TypeDecl::Record(r) => {
                for member in &r.body.members {
                    match member {
                        RecordBodyDecl::Method(method) => {
                            if let Some(body) = &method.body {
                                self.flow_method(
                                    &method.name,
                                    &method.return_type,
                                    body,
                                    &method.modifiers,
                                );
                            }
                        }
                        RecordBodyDecl::Constructor(c) => {
                            let ctx = FlowCtx::default();
                            self.flow_block(&c.body.as_block(), &ctx);
                        }
                        RecordBodyDecl::CompactConstructor(c) => {
                            let ctx = FlowCtx::default();
                            self.flow_block(&c.body.as_block(), &ctx);
                        }
                        RecordBodyDecl::StaticInit(i) => {
                            let ctx = FlowCtx::default();
                            self.flow_block(&i.block, &ctx);
                        }
                        RecordBodyDecl::InstanceInit(i) => {
                            let ctx = FlowCtx::default();
                            self.flow_block(&i.block, &ctx);
                        }
                        RecordBodyDecl::Class(c) => {
                            self.flow_type_decl(&TypeDecl::Class(c.clone()))
                        }
                        RecordBodyDecl::Interface(i) => {
                            self.flow_type_decl(&TypeDecl::Interface(i.clone()))
                        }
                        RecordBodyDecl::Enum(e) => self.flow_type_decl(&TypeDecl::Enum(e.clone())),
                        RecordBodyDecl::Record(r) => {
                            self.flow_type_decl(&TypeDecl::Record(r.clone()))
                        }
                        _ => {}
                    }
                }
            }
            TypeDecl::AnnotationType(a) => {
                for member in &a.body.members {
                    match member {
                        java_lang::ast::AnnotationInterfaceMember::Class(c) => {
                            self.flow_type_decl(&TypeDecl::Class(c.clone()))
                        }
                        java_lang::ast::AnnotationInterfaceMember::Interface(i) => {
                            self.flow_type_decl(&TypeDecl::Interface(i.clone()))
                        }
                        java_lang::ast::AnnotationInterfaceMember::Enum(e) => {
                            self.flow_type_decl(&TypeDecl::Enum(e.clone()))
                        }
                        java_lang::ast::AnnotationInterfaceMember::Record(r) => {
                            self.flow_type_decl(&TypeDecl::Record(r.clone()))
                        }
                        _ => {}
                    }
                }
            }
            TypeDecl::Empty(_) => {}
        }
    }

    fn flow_class_body_decl(&mut self, member: &ClassBodyDecl) {
        match member {
            ClassBodyDecl::Method(method) => {
                if let Some(body) = &method.body {
                    self.flow_method(&method.name, &method.return_type, body, &method.modifiers);
                }
            }
            ClassBodyDecl::Constructor(c) => {
                let ctx = FlowCtx::default();
                self.flow_block(&c.body.as_block(), &ctx);
            }
            ClassBodyDecl::StaticInit(i) => {
                let ctx = FlowCtx::default();
                self.flow_block(&i.block, &ctx);
            }
            ClassBodyDecl::InstanceInit(i) => {
                let ctx = FlowCtx::default();
                self.flow_block(&i.block, &ctx);
            }
            ClassBodyDecl::Class(c) => self.flow_type_decl(&TypeDecl::Class(c.clone())),
            ClassBodyDecl::Interface(i) => self.flow_type_decl(&TypeDecl::Interface(i.clone())),
            ClassBodyDecl::Enum(e) => self.flow_type_decl(&TypeDecl::Enum(e.clone())),
            ClassBodyDecl::Record(r) => self.flow_type_decl(&TypeDecl::Record(r.clone())),
            ClassBodyDecl::AnnotationType(a) => {
                self.flow_type_decl(&TypeDecl::AnnotationType(a.clone()))
            }
            _ => {}
        }
    }

    fn flow_method(
        &mut self,
        name: &java_lang::Ident,
        return_type: &MethodReturnType,
        body: &Block,
        _modifiers: &[Modifier],
    ) {
        let ctx = FlowCtx::default();
        self.flow_block(body, &ctx);
        if matches!(return_type, MethodReturnType::Type(_))
            && block_completes_normally(body)
            && block_contains_switch_stmt(body)
        {
            let _ = name;
            self.report_span(
                body.brace_span.1,
                "missing-return",
                "missing return statement".to_owned(),
            );
        }
    }

    fn flow_block(&mut self, block: &Block, ctx: &FlowCtx) -> bool {
        let mut terminated = false;
        for stmt in &block.stmts {
            if terminated {
                self.report_span(
                    stmt.span(),
                    "unreachable",
                    "unreachable statement".to_owned(),
                );
                continue;
            }
            if self.flow_stmt(stmt, ctx) {
                terminated = true;
            }
        }
        terminated
    }

    fn flow_stmt(&mut self, stmt: &Stmt, ctx: &FlowCtx) -> bool {
        match stmt {
            Stmt::Empty(_)
            | Stmt::Expr(_)
            | Stmt::LocalVarDecl(_)
            | Stmt::Assert(_)
            | Stmt::Yield(_) => false,
            Stmt::Block(block) => self.flow_block(block, ctx),
            Stmt::Labeled(labeled) => {
                if ctx
                    .labels
                    .iter()
                    .any(|(name, _)| name == &labeled.label.name)
                {
                    self.report_span(
                        labeled.label.span(),
                        "duplicate-label",
                        format!("duplicate label: {}", labeled.label.name),
                    );
                }
                let mut inner = ctx.clone();
                let is_loop = matches!(
                    labeled.stmt.as_ref(),
                    Stmt::While(_) | Stmt::DoWhile(_) | Stmt::For(_) | Stmt::EnhancedFor(_)
                );
                inner.labels.push((labeled.label.name.clone(), is_loop));
                self.flow_stmt(&labeled.stmt, &inner);
                false
            }
            Stmt::If(if_stmt) => {
                let then_term = self.flow_stmt(&if_stmt.then_stmt, ctx);
                let else_term = if_stmt
                    .else_clause
                    .as_ref()
                    .is_some_and(|(_, else_stmt)| self.flow_stmt(else_stmt, ctx));
                then_term && else_term
            }
            Stmt::Switch(switch_stmt) => {
                let mut inner = ctx.clone();
                inner.switch_depth += 1;
                for group in &switch_stmt.cases {
                    let mut terminated = false;
                    for stmt in &group.stmts {
                        if terminated {
                            self.report_span(
                                stmt.span(),
                                "unreachable",
                                "unreachable statement".to_owned(),
                            );
                            continue;
                        }
                        if self.flow_stmt(stmt, &inner) {
                            terminated = true;
                        }
                    }
                }
                switch_always_terminates(switch_stmt)
            }
            Stmt::While(while_stmt) => {
                let mut inner = ctx.clone();
                inner.loop_depth += 1;
                self.flow_stmt(&while_stmt.body, &inner);
                let mut cond = &while_stmt.cond;
                while let Expr::Paren { expr, .. } = cond {
                    cond = expr;
                }
                matches!(cond, Expr::Literal(java_lang::ast::Lit::Bool(b)) if b.value)
                    && !stmt_contains_loop_break(&while_stmt.body, 0)
            }
            Stmt::DoWhile(do_while) => {
                let mut inner = ctx.clone();
                inner.loop_depth += 1;
                self.flow_stmt(&do_while.body, &inner);
                let mut cond = &do_while.cond;
                while let Expr::Paren { expr, .. } = cond {
                    cond = expr;
                }
                matches!(cond, Expr::Literal(java_lang::ast::Lit::Bool(b)) if b.value)
                    && !stmt_contains_break(&do_while.body)
            }
            Stmt::For(for_stmt) => {
                let mut inner = ctx.clone();
                inner.loop_depth += 1;
                self.flow_stmt(&for_stmt.body, &inner);
                let infinite = for_stmt.cond.as_ref().is_none_or(|cond| {
                    let mut cond = cond;
                    while let Expr::Paren { expr, .. } = cond {
                        cond = expr;
                    }
                    matches!(cond, Expr::Literal(java_lang::ast::Lit::Bool(b)) if b.value)
                });
                infinite && !stmt_contains_break(&for_stmt.body)
            }
            Stmt::EnhancedFor(enhanced) => {
                let mut inner = ctx.clone();
                inner.loop_depth += 1;
                self.flow_stmt(&enhanced.body, &inner);
                false
            }
            Stmt::Break(jump) => {
                if let Some(label) = &jump.label {
                    if !ctx.labels.iter().any(|(name, _)| name == &label.name) {
                        self.report_span(
                            jump.span(),
                            "undefined-label",
                            format!("undefined label: {}", label.name),
                        );
                    }
                } else if ctx.loop_depth == 0 && ctx.switch_depth == 0 {
                    self.report_span(
                        jump.span(),
                        "break-outside",
                        "break outside switch or loop".to_owned(),
                    );
                }
                true
            }
            Stmt::Continue(jump) => {
                if let Some(label) = &jump.label {
                    if !ctx
                        .labels
                        .iter()
                        .any(|(name, is_loop)| name == &label.name && *is_loop)
                    {
                        self.report_span(
                            jump.span(),
                            "undefined-label",
                            format!("undefined label: {}", label.name),
                        );
                    }
                } else if ctx.loop_depth == 0 {
                    self.report_span(
                        jump.span(),
                        "continue-outside",
                        "continue outside of loop".to_owned(),
                    );
                }
                true
            }
            Stmt::Return(_) | Stmt::Throw(_) => true,
            Stmt::Synchronized(sync) => self.flow_block(&sync.body, ctx),
            Stmt::Try(try_stmt) => {
                match try_stmt {
                    TryStmt::Basic {
                        block,
                        catches,
                        finally_block,
                        ..
                    } => {
                        self.flow_block(block, ctx);
                        for catch in catches {
                            self.flow_block(&catch.block, ctx);
                        }
                        if let Some((_, finally)) = finally_block {
                            self.flow_block(finally, ctx);
                        }
                    }
                    TryStmt::TryWithResources {
                        block,
                        catches,
                        finally_block,
                        ..
                    } => {
                        self.flow_block(block, ctx);
                        for catch in catches {
                            self.flow_block(&catch.block, ctx);
                        }
                        if let Some((_, finally)) = finally_block {
                            self.flow_block(finally, ctx);
                        }
                    }
                }
                false
            }
            Stmt::ClassDecl(decl) => {
                self.flow_type_decl(decl);
                false
            }
        }
    }

    fn check_field_decl(&mut self, field: &FieldDecl, in_interface: bool) {
        if has_default(&field.modifiers) {
            self.report_span(
                field.ty.span(),
                "modifier-not-allowed",
                "modifier default not allowed here".to_owned(),
            );
        }
        if in_interface && (has_private(&field.modifiers) || has_protected(&field.modifiers)) {
            self.report_span(
                field.ty.span(),
                "illegal-modifiers",
                "modifier not allowed on interface field".to_owned(),
            );
        }
        if matches!(field.ty, Type::Void(_)) {
            self.report_span(
                field.ty.span(),
                "void-type",
                "unexpected type: void".to_owned(),
            );
        }
        if type_ast_is_var(&field.ty) {
            self.report_span(
                field.ty.span(),
                "var-not-allowed",
                "'var' is not allowed here".to_owned(),
            );
        }
        self.check_modifiers(&field.modifiers, "FIELD");
        self.check_annotations(&field.modifiers, "FIELD");
        self.check_type_ast(&field.ty);
        if has_abstract(&field.modifiers)
            || has_native(&field.modifiers)
            || has_default(&field.modifiers)
        {
            self.report_span(
                field
                    .modifiers
                    .first()
                    .map_or(field.ty.span(), |m| m.span()),
                "illegal-field-modifier",
                "modifier not allowed here".to_owned(),
            );
        }
        let _ = in_interface;
    }

    fn check_method_decl(
        &mut self,
        method: &MethodDecl,
        owner_key: &str,
        owner_name: &str,
        in_interface: bool,
        owner_abstract: bool,
    ) {
        self.check_modifiers(&method.modifiers, "METHOD");
        self.check_annotations(&method.modifiers, "METHOD");
        let mut method_type_vars = HashMap::new();
        if let Some(type_params) = &method.type_params {
            for param in &type_params.params {
                let var = crate::types::alloc_var(&param.name.name);
                method_type_vars.insert(param.name.name.clone(), ty::var_type(var));
            }
        }
        self.type_var_frames.push(method_type_vars);
        if let MethodReturnType::Type(ty_ast) = &method.return_type {
            if type_ast_is_var(ty_ast) {
                self.report_span(
                    ty_ast.span(),
                    "var-not-allowed",
                    "'var' is not allowed here".to_owned(),
                );
            }
            self.check_type_ast(ty_ast);
        }
        for param in &method.params {
            match param {
                FormalParameter::Normal { ty, .. } | FormalParameter::VarArgs { ty, .. } => {
                    if type_ast_is_var(ty) {
                        self.report_span(
                            ty.span(),
                            "var-not-allowed",
                            "'var' is not allowed here".to_owned(),
                        );
                    }
                    self.check_type_ast(ty)
                }
            }
        }
        self.check_throws_clause(method.throws_clause.as_ref());
        self.check_type_parameters(&method.type_params, &format!("method {}", method.name.name));
        let is_static = has_static(&method.modifiers);
        let is_abstract = has_abstract(&method.modifiers);
        let is_private = has_private(&method.modifiers);
        let is_default = has_default(&method.modifiers);
        let is_native = has_native(&method.modifiers);
        let span = method.name.span();
        if is_default && !in_interface {
            self.report_span(
                method
                    .modifiers
                    .iter()
                    .find(|m| matches!(m, Modifier::Default(_)))
                    .map_or(span, |m| m.span()),
                "modifier-not-allowed",
                "modifier default not allowed here".to_owned(),
            );
        }
        if is_abstract
            && (is_static
                || is_private
                || has_final(&method.modifiers)
                || method
                    .modifiers
                    .iter()
                    .any(|m| matches!(m, Modifier::Strictfp(_))))
        {
            self.report_span(
                span,
                "illegal-method-modifiers",
                "illegal combination of modifiers".to_owned(),
            );
        }
        if method.body.is_some() && (is_abstract || is_native) {
            self.report_span(
                span,
                "illegal-method-modifiers",
                "abstract and native methods cannot have a body".to_owned(),
            );
        }
        if method
            .modifiers
            .iter()
            .any(|m| matches!(m, Modifier::Transient(_) | Modifier::Volatile(_)))
        {
            self.report_span(
                span,
                "modifier-not-allowed",
                "modifier not allowed here".to_owned(),
            );
        }
        for (index, param) in method.params.iter().enumerate() {
            if matches!(param, FormalParameter::VarArgs { .. }) && index + 1 != method.params.len()
            {
                let pspan = match param {
                    FormalParameter::VarArgs { ellipsis_span, .. } => *ellipsis_span,
                    _ => span,
                };
                self.report_span(
                    pspan,
                    "varargs-not-last",
                    "varargs parameter must be the last parameter".to_owned(),
                );
            }
        }
        if in_interface
            && (has_protected(&method.modifiers)
                || has_final(&method.modifiers)
                || has_native(&method.modifiers)
                || method
                    .modifiers
                    .iter()
                    .any(|m| matches!(m, Modifier::Synchronized(_))))
        {
            self.report_span(
                span,
                "illegal-method-modifiers",
                "modifier not allowed in interface method".to_owned(),
            );
        }
        let overrides_object = in_interface
            && is_default
            && match method.name.name.as_str() {
                "toString" | "hashCode" => method.params.is_empty(),
                "equals" => method.params.len() == 1,
                _ => false,
            };
        if overrides_object {
            self.report_span(
                span,
                "illegal-method-modifiers",
                "default method overrides a member of java.lang.Object".to_owned(),
            );
        }
        for param in &method.params {
            match param {
                FormalParameter::Normal { modifiers, .. }
                | FormalParameter::VarArgs { modifiers, .. } => {
                    self.check_annotations(modifiers, "PARAMETER");
                }
            }
        }
        if in_interface {
            if (is_private || is_static || is_default) && method.body.is_none() && !is_native {
                self.report_span(
                    span,
                    "missing-method-body",
                    "missing method body, or declare abstract".to_owned(),
                );
            }
        } else if method.body.is_none() && !is_native {
            if is_abstract && !owner_abstract {
                self.report_span(
                    span,
                    "abstract-in-concrete",
                    format!(
                        "{owner_name} is not abstract and does not override abstract method {}",
                        method.name.name
                    ),
                );
            } else if !is_abstract && !owner_abstract {
                self.report_span(
                    span,
                    "missing-method-body",
                    "missing method body, or declare abstract".to_owned(),
                );
            }
        }
        if let Some(annotation) = annotation_span(&method.modifiers, "SafeVarargs") {
            let last_varargs = method
                .params
                .last()
                .is_some_and(|param| matches!(param, FormalParameter::VarArgs { .. }));
            if !last_varargs {
                self.report_span(
                    annotation,
                    "safevarargs",
                    "Invalid java.lang.SafeVarargs annotation. Method is not a varargs method."
                        .to_owned(),
                );
            }
        }
        if annotation_span(&method.modifiers, "Override").is_some()
            && method.type_params.is_none()
            && !self.method_overrides(method, owner_key)
            && self.universe.doc_classes.contains_key(owner_key)
            && self.universe.hierarchy_complete(owner_key)
            && !matches!(
                method.name.name.as_str(),
                "toString" | "hashCode" | "equals" | "clone" | "finalize"
            )
        {
            self.report_span(
                span,
                "override-invalid",
                "method does not override or implement a method from a supertype".to_owned(),
            );
        }
        if in_interface
            && method.body.is_some()
            && !is_static
            && !is_private
            && !is_default
            && !has_annotation(&method.modifiers, "Override")
        {
            let body_span = method
                .body
                .as_ref()
                .map(|body| body.brace_span.0)
                .unwrap_or(span);
            self.report_span(
                body_span,
                "interface-method-body",
                "interface methods cannot have a body without default or static".to_owned(),
            );
        }
        self.type_var_frames.pop();
    }

    fn method_overrides(&mut self, method: &MethodDecl, owner_key: &str) -> bool {
        let owner_info = self.universe.doc_classes.get(owner_key).cloned();
        let mut vars: HashMap<String, TypeId> = HashMap::new();
        let mut enclosing_chain = self.class_enclosing_chain(owner_key);
        if !enclosing_chain.contains(&owner_key.to_owned()) {
            enclosing_chain.insert(0, owner_key.to_owned());
        }
        for key in enclosing_chain.iter().rev() {
            if let Some(info) = self.universe.doc_classes.get(key)
                && info.key != owner_key
            {
                for param in &info.type_params {
                    vars.insert(param.name.clone(), ty::var_type(param.var));
                }
            }
        }
        if let Some(info) = &owner_info {
            for param in &info.type_params {
                vars.insert(param.name.clone(), ty::var_type(param.var));
            }
        }
        let mut parse_enclosing = self.class_enclosing_chain(owner_key);
        if !parse_enclosing.contains(&owner_key.to_owned()) {
            parse_enclosing.insert(0, owner_key.to_owned());
        }
        let ctx = self.parse_ctx_with(&parse_enclosing, &[]);
        let (_, vars) = self.parse_type_params(&method.type_params, &ctx, &vars);
        let normalize = |name: String| {
            if name == "unknown" {
                "java.lang.Object".to_owned()
            } else {
                name.replace("unknown", "java.lang.Object")
            }
        };
        let mut sig: Vec<String> = method
            .params
            .iter()
            .map(|param| match param {
                FormalParameter::Normal { ty, .. } => {
                    normalize(ty::erased_name(self.ast_type_ctx(ty, &ctx, &vars)))
                }
                FormalParameter::VarArgs { ty, .. } => normalize(ty::erased_name(ty::array(
                    self.ast_type_ctx(ty, &ctx, &vars),
                ))),
            })
            .collect();
        sig.sort();
        let (ancestors, hierarchy_complete) = self.ancestor_infos(owner_key);
        if !hierarchy_complete {
            // Do not claim a method overrides nothing when part of the
            // supertype hierarchy is unknown.
            return true;
        }
        if ancestors.is_empty() {
            let has_parent = self
                .universe
                .doc_classes
                .get(owner_key)
                .is_some_and(|info| info.superclass.is_some() || !info.interfaces.is_empty());
            if !has_parent {
                return false;
            }
        }
        let name = method.name.name.as_str();
        for (current_ty, ancestor) in ancestors {
            let subst = ty::class_of(current_ty)
                .map(|class_ty| ancestor.type_vars_subst(&class_ty.args))
                .unwrap_or_default();
            for member in &ancestor.members {
                if !member.is_method() || member.name != name || member.visibility.is_private() {
                    continue;
                }
                let mut unresolved_var = false;
                let mut erased: Vec<String> = Vec::new();
                for &param in &member.params {
                    let substituted = ty::substitute(param, &subst);
                    if type_contains_open_var(substituted) {
                        unresolved_var = true;
                    }
                    let name = ty::erased_name(substituted);
                    if name == "unknown"
                        || (!name.contains('.')
                            && !name.ends_with("[]")
                            && !matches!(
                                name.as_str(),
                                "byte"
                                    | "short"
                                    | "int"
                                    | "long"
                                    | "float"
                                    | "double"
                                    | "char"
                                    | "boolean"
                                    | "void"
                            )
                            && !self.universe.class_exists(&name))
                    {
                        unresolved_var = true;
                    }
                    let norm = if name == "unknown" {
                        "java.lang.Object".to_owned()
                    } else {
                        name.replace("unknown", "java.lang.Object")
                    };
                    erased.push(norm);
                }
                erased.sort();
                if erased == sig {
                    return true;
                }
                if unresolved_var && member.params.len() == method.params.len() {
                    // An enclosing or generic parameter type could not be
                    // substituted (for example a qualified generic supertype);
                    // do not claim the method overrides nothing.
                    return true;
                }
            }
        }
        false
    }

    fn ancestor_infos(&mut self, key: &str) -> (Vec<(TypeId, ClassInfo)>, bool) {
        let mut result = Vec::new();
        let Some(info) = self.universe.doc_classes.get(key).cloned() else {
            return (result, false);
        };
        let mut complete = true;
        let mut queue: std::collections::VecDeque<TypeId> = std::collections::VecDeque::new();
        if let Some(superclass) = info.superclass {
            queue.push_back(superclass);
        }
        for interface in &info.interfaces {
            queue.push_back(*interface);
        }
        let mut seen: HashSet<String> = HashSet::new();
        while let Some(current) = queue.pop_front() {
            let Some(class_ty) = ty::class_of(current) else {
                complete = false;
                continue;
            };
            let name = class_ty.name.to_string();
            if !seen.insert(name.clone()) {
                continue;
            }
            let Some(parent) = self.universe.class_info(&name) else {
                complete = false;
                continue;
            };
            let subst = parent.type_vars_subst(&class_ty.args);
            if let Some(superclass) = parent.superclass {
                queue.push_back(ty::substitute(superclass, &subst));
            }
            for &interface in &parent.interfaces {
                queue.push_back(ty::substitute(interface, &subst));
            }
            result.push((current, (*parent).clone()));
        }
        (result, complete)
    }

    fn functional_abstract_count(&mut self, key: &str) -> usize {
        fn collect(
            universe: &mut crate::typeenv::Universe,
            key: &str,
            visited: &mut HashSet<String>,
            methods: &mut HashMap<String, bool>,
        ) {
            if !visited.insert(key.to_owned()) {
                return;
            }
            let Some(info) = universe.class_info(key) else {
                return;
            };
            for interface in &info.interfaces {
                if let Some(name) = ty::class_name(*interface) {
                    collect(universe, name.as_ref(), visited, methods);
                }
            }
            for member in &info.members {
                if member.kind != SymbolKind::Method
                    || member.is_static
                    || member.visibility.is_private()
                    || is_object_signature(member)
                {
                    continue;
                }
                let concrete = !member.is_abstract || member.is_default || member.is_final;
                let key = format!("{}({})", member.name, member.params.len());
                methods.insert(key, !concrete);
            }
        }
        let mut visited = HashSet::new();
        let mut methods = HashMap::new();
        collect(&mut self.universe, key, &mut visited, &mut methods);
        methods.values().filter(|is_abstract| **is_abstract).count()
    }

    fn check_override_methods(&mut self, key: &str) {
        let Some(info) = self.universe.doc_classes.get(key).cloned() else {
            return;
        };
        let ancestors = self.ancestor_infos(key).0;
        for member in &info.members {
            if !member.is_method() {
                continue;
            }
            let mut sig: Vec<String> = member
                .params
                .iter()
                .map(|&param| ty::erased_name(param))
                .collect();
            sig.sort();
            let mut overridden: Option<(TypeId, ClassInfo, MemberInfo)> = None;
            for (current_ty, ancestor) in &ancestors {
                let subst = ty::class_of(*current_ty)
                    .map(|class_ty| ancestor.type_vars_subst(&class_ty.args))
                    .unwrap_or_default();
                for base in &ancestor.members {
                    if !base.is_method() || base.name != member.name || base.visibility.is_private()
                    {
                        continue;
                    }
                    if ancestor.kind == SymbolKind::Interface && base.is_static {
                        continue;
                    }
                    let mut base_sig: Vec<String> = base
                        .params
                        .iter()
                        .map(|&param| ty::erased_name(ty::substitute(param, &subst)))
                        .collect();
                    base_sig.sort();
                    if base_sig == sig {
                        overridden = Some((*current_ty, ancestor.clone(), base.clone()));
                        break;
                    }
                }
                if overridden.is_some() {
                    break;
                }
            }
            let Some((base_ty, ancestor, base)) = overridden else {
                continue;
            };
            let subst = ty::class_of(base_ty)
                .map(|class_ty| ancestor.type_vars_subst(&class_ty.args))
                .unwrap_or_default();
            let base_throws: Vec<TypeId> = base
                .throws
                .iter()
                .map(|&th| ty::substitute(th, &subst))
                .collect();
            for &th in &member.throws {
                if !self.is_checked_exception(th) {
                    continue;
                }
                let allowed = base_throws
                    .iter()
                    .any(|&base_th| self.universe.is_subtype(th, base_th));
                if !allowed {
                    if let Some((s, e)) = member.name_span {
                        let text = Self::type_text(th);
                        self.report_span_original(
                            Span::new(s, e),
                            "override-throws",
                            format!("overridden method does not throw {text}"),
                        );
                    }
                }
            }
            let Some((s, e)) = member.name_span else {
                continue;
            };
            if base.is_final {
                self.report_span_original(
                    Span::new(s, e),
                    "override-final",
                    format!(
                        "{} cannot override {}; overridden method is final",
                        member.name, base.name
                    ),
                );
            }
            if base.is_static != member.is_static {
                self.report_span_original(
                    Span::new(s, e),
                    "override-static",
                    format!(
                        "{} cannot override {}; overridden method is {}",
                        member.name,
                        base.name,
                        if base.is_static { "static" } else { "instance" }
                    ),
                );
            }
            if access_weaker(member.visibility, base.visibility) {
                self.report_span_original(
                    Span::new(s, e),
                    "override-access",
                    format!(
                        "{} cannot override {}; attempting to assign weaker access privileges",
                        member.name, base.name
                    ),
                );
            }
            let base_ret = ty::substitute(base.return_type, &subst);
            let my_ret = member.return_type;
            let void_mismatch = ty::is_void(base_ret) != ty::is_void(my_ret);
            let generic_method = !member.type_params.is_empty() || !base.type_params.is_empty();
            if !generic_method
                && (void_mismatch
                    || (!ty::is_unknown(base_ret)
                        && !ty::is_unknown(my_ret)
                        && !ty::is_void(base_ret)
                        && !ty::is_void(my_ret)
                        && ty::render_type(my_ret) != ty::render_type(base_ret)
                        && !type_has_generic_shape(my_ret)
                        && !type_has_generic_shape(base_ret)
                        && !matches!(ty::get(my_ret), ty::Ty::Var(_))
                        && !matches!(ty::get(base_ret), ty::Ty::Var(_))
                        && !self.universe.is_subtype(my_ret, base_ret)))
            {
                self.report_span_original(
                    Span::new(s, e),
                    "override-return",
                    format!(
                        "{} cannot override {}; return type {} is not compatible with {}",
                        member.name,
                        base.name,
                        ty::render_type(my_ret),
                        ty::render_type(base_ret)
                    ),
                );
            }
        }
    }

    fn check_abstract_implementation(&mut self, key: &str, span: Span) {
        let Some(info) = self.universe.doc_classes.get(key).cloned() else {
            return;
        };
        if info.is_abstract || info.kind == SymbolKind::Interface {
            return;
        }
        let (ancestors, hierarchy_complete) = self.ancestor_infos(key);
        if !hierarchy_complete {
            return;
        }
        let mut concrete: HashSet<(String, Vec<String>)> = HashSet::new();
        let add_concrete =
            |member: &MemberInfo, subst: &Subst, set: &mut HashSet<(String, Vec<String>)>| {
                if member.is_method() && !member.is_abstract && !member.is_static {
                    let mut sig: Vec<String> = member
                        .params
                        .iter()
                        .map(|&p| {
                            let substituted = ty::substitute(p, subst);
                            ty::erased_name(substituted)
                        })
                        .collect();
                    sig.sort();
                    set.insert((member.name.clone(), sig));
                }
            };
        let empty = Subst::new();
        for member in &info.members {
            add_concrete(member, &empty, &mut concrete);
        }
        for (current_ty, ancestor) in &ancestors {
            let subst = ty::class_of(*current_ty)
                .map(|class_ty| ancestor.type_vars_subst(&class_ty.args))
                .unwrap_or_default();
            for member in &ancestor.members {
                if member.is_method() && !member.is_static {
                    add_concrete(member, &subst, &mut concrete);
                }
            }
        }
        // Conflicting inherited default methods from unrelated interfaces.
        let mut defaults: HashMap<(String, Vec<String>), Vec<TypeId>> = HashMap::new();
        let mut overridden: HashSet<(String, Vec<String>)> = HashSet::new();
        let empty_subst = Subst::new();
        for member in &info.members {
            if member.is_method() && !member.is_abstract && !member.is_static {
                let mut sig: Vec<String> =
                    member.params.iter().map(|&p| ty::erased_name(p)).collect();
                sig.sort();
                overridden.insert((member.name.clone(), sig));
            }
        }
        for (current_ty, ancestor) in &ancestors {
            let subst = ty::class_of(*current_ty)
                .map(|class_ty| ancestor.type_vars_subst(&class_ty.args))
                .unwrap_or_default();
            if ancestor.kind == SymbolKind::Interface {
                for member in &ancestor.members {
                    if member.is_method() && member.is_default && !member.is_static {
                        let mut sig: Vec<String> = member
                            .params
                            .iter()
                            .map(|&p| ty::erased_name(ty::substitute(p, &subst)))
                            .collect();
                        sig.sort();
                        defaults
                            .entry((member.name.clone(), sig))
                            .or_default()
                            .push(*current_ty);
                    }
                }
            } else {
                for member in &ancestor.members {
                    if member.is_method() && !member.is_abstract && !member.is_static {
                        let mut sig: Vec<String> = member
                            .params
                            .iter()
                            .map(|&p| ty::erased_name(ty::substitute(p, &subst)))
                            .collect();
                        sig.sort();
                        overridden.insert((member.name.clone(), sig));
                    }
                }
            }
        }
        let _ = empty_subst;
        let mut conflicting: Vec<String> = Vec::new();
        for (sig, interfaces) in &defaults {
            if overridden.contains(sig) {
                continue;
            }
            // A default method declared in a more specific subinterface
            // overrides the inherited default; only the most specific
            // providers can conflict.
            let mut maximal: Vec<TypeId> = Vec::new();
            for (i, &a) in interfaces.iter().enumerate() {
                let overridden_by_more_specific = interfaces
                    .iter()
                    .enumerate()
                    .any(|(j, &b)| i != j && a != b && self.universe.is_subtype(b, a));
                if !overridden_by_more_specific && !maximal.contains(&a) {
                    maximal.push(a);
                }
            }
            let mut unrelated = false;
            for i in 0..maximal.len() {
                for j in (i + 1)..maximal.len() {
                    let a = maximal[i];
                    let b = maximal[j];
                    if !self.universe.is_subtype(a, b) && !self.universe.is_subtype(b, a) {
                        unrelated = true;
                    }
                }
            }
            if unrelated {
                conflicting.push(sig.0.clone());
            }
        }
        if !conflicting.is_empty() && info.kind != SymbolKind::Interface {
            conflicting.sort();
            self.report_span_original(
                info.name_span
                    .map(|(s, e)| Span::new(s, e))
                    .unwrap_or_else(|| Span::new(0, 0)),
                "default-conflict",
                format!(
                    "{} inherits unrelated defaults for {}",
                    info.name, conflicting[0]
                ),
            );
        }
        let mut missing: Option<String> = None;
        for (current_ty, ancestor) in &ancestors {
            let subst = ty::class_of(*current_ty)
                .map(|class_ty| ancestor.type_vars_subst(&class_ty.args))
                .unwrap_or_default();
            for member in &ancestor.members {
                if !member.is_method() || !member.is_abstract || member.is_static {
                    continue;
                }
                if is_object_signature(member) {
                    continue;
                }
                let resolved_params: Vec<TypeId> = member
                    .params
                    .iter()
                    .map(|&p| ty::substitute(p, &subst))
                    .collect();
                let uncertain = resolved_params.iter().any(|&p| {
                    ty::is_unknown(p)
                        || ty::class_name(p).is_some_and(|name| {
                            !name.contains('.')
                                && self.universe.class_info(&name).is_none()
                                && ty::prim_of(p).is_none()
                        })
                });
                if uncertain {
                    continue;
                }
                let mut sig: Vec<String> = resolved_params
                    .iter()
                    .map(|&p| ty::erased_name(p))
                    .collect();
                sig.sort();
                let mut erased_sig: Vec<String> = member
                    .params
                    .iter()
                    .map(|&p| ty::erased_name(ty::erase(p)))
                    .collect();
                erased_sig.sort();
                if !concrete.contains(&(member.name.clone(), sig))
                    && !concrete.contains(&(member.name.clone(), erased_sig))
                {
                    missing = Some(format!(
                        "{} is not abstract and does not override abstract method {}()",
                        info.name, member.name
                    ));
                    break;
                }
            }
            if missing.is_some() {
                break;
            }
        }
        if let Some(message) = missing {
            self.report_span(span, "abstract-missing", message);
        }
    }

    fn check_constructor_decl(
        &mut self,
        constructor: &ConstructorDecl,
        owner_key: &str,
        in_interface: bool,
    ) {
        self.check_modifiers(&constructor.modifiers, "CONSTRUCTOR");
        if let Some(java_lang::ast::ExplicitConstructorCall::This { .. }) =
            constructor.body.explicit_constructor_call
            && self
                .universe
                .doc_classes
                .get(owner_key)
                .is_some_and(|info| {
                    info.members
                        .iter()
                        .filter(|member| member.is_constructor())
                        .count()
                        == 1
                })
        {
            self.report_span(
                constructor.name.span(),
                "recursive-constructor-invocation",
                "recursive constructor invocation".to_owned(),
            );
        }
        for param in &constructor.params {
            match param {
                FormalParameter::Normal { modifiers, .. }
                | FormalParameter::VarArgs { modifiers, .. } => {
                    self.check_annotations(modifiers, "PARAMETER");
                }
            }
        }
        self.check_annotations(&constructor.modifiers, "CONSTRUCTOR");
        for param in &constructor.params {
            match param {
                FormalParameter::Normal { ty, .. } | FormalParameter::VarArgs { ty, .. } => {
                    if type_ast_is_var(ty) {
                        self.report_span(
                            ty.span(),
                            "var-not-allowed",
                            "'var' is not allowed here".to_owned(),
                        );
                    }
                    self.check_type_ast(ty)
                }
            }
        }
        self.check_throws_clause(constructor.throws_clause.as_ref());
        self.check_type_parameters(
            &constructor.type_params,
            &format!("constructor {}", constructor.name.name),
        );
        let span = constructor.name.span();
        for (index, param) in constructor.params.iter().enumerate() {
            if matches!(param, FormalParameter::VarArgs { .. })
                && index + 1 != constructor.params.len()
            {
                let pspan = match param {
                    FormalParameter::VarArgs { ellipsis_span, .. } => *ellipsis_span,
                    _ => span,
                };
                self.report_span(
                    pspan,
                    "varargs-not-last",
                    "varargs parameter must be the last parameter".to_owned(),
                );
            }
        }
        if has_abstract(&constructor.modifiers)
            || in_interface
            || has_static(&constructor.modifiers)
            || has_final(&constructor.modifiers)
            || has_native(&constructor.modifiers)
        {
            self.report_span(
                span,
                "illegal-constructor",
                "modifier not allowed here".to_owned(),
            );
        }
        if let Some(info) = self.universe.doc_classes.get(owner_key).cloned()
            && info.kind == SymbolKind::Enum
            && (has_public(&constructor.modifiers) || has_protected(&constructor.modifiers))
        {
            self.report_span(
                span,
                "enum-constructor-access",
                "modifier not allowed here: enum constructors cannot be public or protected"
                    .to_owned(),
            );
        }
        if !in_interface {
            self.check_implicit_super(
                owner_key,
                constructor.body.explicit_constructor_call.is_some(),
                span,
            );
        }
    }
}

fn collect_sealed_type(
    decl: &TypeDecl,
    enclosing: Option<&str>,
    package: &str,
    out: &mut Vec<(String, Vec<String>, Span)>,
) {
    let key_of = |name: &str, enclosing: Option<&str>| -> String {
        if let Some(outer) = enclosing {
            format!("{outer}.{name}")
        } else if package.is_empty() {
            name.to_owned()
        } else {
            format!("{package}.{name}")
        }
    };
    match decl {
        TypeDecl::Class(c) => {
            let key = key_of(&c.name.name, enclosing);
            if let Some(permits) = &c.permits_clause {
                out.push((
                    key.clone(),
                    permits.types.iter().filter_map(type_simple_name).collect(),
                    c.name.span(),
                ));
            }
            for member in &c.body.declarations {
                match member {
                    ClassBodyDecl::Class(inner) => collect_sealed_type(
                        &TypeDecl::Class(inner.clone()),
                        Some(&key),
                        package,
                        out,
                    ),
                    ClassBodyDecl::Interface(inner) => collect_sealed_type(
                        &TypeDecl::Interface(inner.clone()),
                        Some(&key),
                        package,
                        out,
                    ),
                    ClassBodyDecl::Enum(inner) => collect_sealed_type(
                        &TypeDecl::Enum(inner.clone()),
                        Some(&key),
                        package,
                        out,
                    ),
                    ClassBodyDecl::Record(inner) => collect_sealed_type(
                        &TypeDecl::Record(inner.clone()),
                        Some(&key),
                        package,
                        out,
                    ),
                    _ => {}
                }
            }
        }
        TypeDecl::Interface(i) => {
            let key = key_of(&i.name.name, enclosing);
            if let Some(permits) = &i.permits_clause {
                out.push((
                    key.clone(),
                    permits.types.iter().filter_map(type_simple_name).collect(),
                    i.name.span(),
                ));
            }
            for member in &i.body.members {
                match member {
                    InterfaceMemberDecl::Class(inner) => collect_sealed_type(
                        &TypeDecl::Class(inner.clone()),
                        Some(&key),
                        package,
                        out,
                    ),
                    InterfaceMemberDecl::Interface(inner) => collect_sealed_type(
                        &TypeDecl::Interface(inner.clone()),
                        Some(&key),
                        package,
                        out,
                    ),
                    InterfaceMemberDecl::Enum(inner) => collect_sealed_type(
                        &TypeDecl::Enum(inner.clone()),
                        Some(&key),
                        package,
                        out,
                    ),
                    InterfaceMemberDecl::Record(inner) => collect_sealed_type(
                        &TypeDecl::Record(inner.clone()),
                        Some(&key),
                        package,
                        out,
                    ),
                    _ => {}
                }
            }
        }
        TypeDecl::Enum(e) => {
            let key = key_of(&e.name.name, enclosing);
            for member in &e.body.members {
                match member {
                    ClassBodyDecl::Class(inner) => collect_sealed_type(
                        &TypeDecl::Class(inner.clone()),
                        Some(&key),
                        package,
                        out,
                    ),
                    _ => {}
                }
            }
        }
        TypeDecl::Record(r) => {
            let key = key_of(&r.name.name, enclosing);
            for member in &r.body.members {
                match member {
                    RecordBodyDecl::Class(inner) => collect_sealed_type(
                        &TypeDecl::Class(inner.clone()),
                        Some(&key),
                        package,
                        out,
                    ),
                    _ => {}
                }
            }
        }
        _ => {}
    }
}

fn type_simple_name(ty: &Type) -> Option<String> {
    match ty {
        Type::Reference(ReferenceType::ClassOrInterfaceType(class)) => {
            Some(class.path.last_ident().name.clone())
        }
        _ => None,
    }
}

fn access_weaker(member: Visibility, base: Visibility) -> bool {
    fn rank(v: Visibility) -> u8 {
        match v {
            Visibility::Private => 0,
            Visibility::Package => 1,
            Visibility::Protected => 2,
            Visibility::Public => 3,
        }
    }
    rank(member) < rank(base)
}

fn is_object_signature(member: &crate::typeenv::MemberInfo) -> bool {
    match member.name.as_str() {
        "toString" | "hashCode" => member.params.is_empty(),
        "equals" => {
            member.params.len() == 1
                && ty::class_name(member.params[0])
                    .is_some_and(|name| name.as_ref() == "java.lang.Object")
        }
        _ => false,
    }
}

impl Engine<'_> {
    fn current_class_keys(&self) -> Vec<String> {
        self.classes.iter().map(|f| f.key.clone()).collect()
    }

    fn same_nest(&mut self, owner_key: &str) -> bool {
        for key in self.current_class_keys() {
            if key == owner_key
                || key.starts_with(&format!("{owner_key}."))
                || owner_key.starts_with(&format!("{key}."))
                || key.starts_with(&format!("{owner_key}$"))
                || owner_key.starts_with(&format!("{key}$"))
            {
                return true;
            }
            let current_flat = key.replace('$', ".");
            let owner_flat = owner_key.replace('$', ".");
            let current_parts: Vec<&str> = current_flat.split('.').collect();
            let owner_parts: Vec<&str> = owner_flat.split('.').collect();
            let mut common = Vec::new();
            for (a, b) in current_parts.iter().zip(owner_parts.iter()) {
                if a == b {
                    common.push(*a);
                } else {
                    break;
                }
            }
            if let Some(last) = common.last()
                && last.chars().next().is_some_and(|c| c.is_uppercase())
            {
                let prefix = common.join(".");
                if self.universe.doc_classes.contains_key(&prefix)
                    || self.universe.class_info(&prefix).is_some()
                {
                    return true;
                }
            }
        }
        false
    }

    fn current_is_subclass(&mut self, owner_key: &str) -> bool {
        for ty_id in self.classes.iter().rev().map(|f| f.self_ty) {
            if self
                .universe
                .supertype_closure(ty_id)
                .into_iter()
                .any(|sup| ty::class_name(sup).is_some_and(|name| name.as_ref() == owner_key))
            {
                return true;
            }
        }
        false
    }

    pub(super) fn member_access_allowed(
        &mut self,
        owner_key: &str,
        owner_package: &str,
        _owner_name: &str,
        visibility: Visibility,
        _member_name: &str,
        receiver_ty: Option<TypeId>,
    ) -> bool {
        match visibility {
            Visibility::Public => true,
            Visibility::Private => self.same_nest(owner_key),
            Visibility::Package => self.package == owner_package || self.same_nest(owner_key),
            Visibility::Protected => {
                if self.package == owner_package || self.same_nest(owner_key) {
                    return true;
                }
                if !self.current_is_subclass(owner_key) {
                    return false;
                }
                let _ = receiver_ty;
                true
            }
        }
    }

    fn report_access_denied(
        &mut self,
        span: Span,
        member_name: &str,
        owner_name: &str,
        visibility: Visibility,
    ) {
        let keyword = match visibility {
            Visibility::Private => "private",
            Visibility::Protected => "protected",
            Visibility::Package => "package",
            Visibility::Public => "public",
        };
        self.report_span(
            span,
            "access-denied",
            format!("{member_name} has {keyword} access in {owner_name}"),
        );
    }

    fn hierarchy_complete(&mut self, ty_id: TypeId) -> bool {
        match ty::get(ty_id) {
            ty::Ty::Unknown | ty::Ty::Null | ty::Ty::Void => false,
            ty::Ty::Prim(_) | ty::Ty::Array(_) => true,
            ty::Ty::Var(_) | ty::Ty::Wildcard { .. } | ty::Ty::Intersection(_) => false,
            ty::Ty::Class(class_ty) => {
                let key = class_ty.name.to_string();
                if let Some(&cached) = self.hierarchy_cache.get(&key) {
                    return cached;
                }
                let mut stack: Vec<String> = vec![key.clone()];
                let mut seen: HashSet<String> = HashSet::new();
                let mut complete = true;
                while let Some(name) = stack.pop() {
                    if !seen.insert(name.clone()) {
                        continue;
                    }
                    let Some(info) = self.universe.class_info(&name) else {
                        complete = false;
                        break;
                    };
                    if let Some(superclass) = info.superclass
                        && let Some(super_name) = ty::class_name(superclass)
                    {
                        stack.push(super_name.to_string());
                    }
                    for interface in &info.interfaces {
                        if let Some(name) = ty::class_name(*interface) {
                            stack.push(name.to_string());
                        }
                    }
                }
                if complete {
                    self.hierarchy_cache.insert(key, true);
                }
                complete
            }
        }
    }

    pub(super) fn receiver_is_known(&mut self, ty_id: TypeId) -> bool {
        if ty::is_unknown(ty_id) {
            return false;
        }
        self.hierarchy_complete(ty_id)
    }

    /// Explicit certainty result of the type engine: true only when every
    /// class in the type and its hierarchy is resolved and no wildcard capture
    /// or unresolved inference variable is part of the type. Every diagnostic
    /// check that depends on a type consults this before reporting.
    pub(super) fn type_is_certain(&mut self, ty_id: TypeId) -> bool {
        if let Some(&cached) = self.certain_types.get(&ty_id) {
            return cached;
        }
        let mut seen = HashSet::new();
        let result = self.type_is_certain_depth(ty_id, 0, &mut seen);
        if self.certain_types.len() < 65536 {
            self.certain_types.insert(ty_id, result);
        }
        result
    }

    fn type_is_certain_depth(
        &mut self,
        ty_id: TypeId,
        depth: usize,
        seen: &mut HashSet<TypeId>,
    ) -> bool {
        if depth > 24 {
            return false;
        }
        if !seen.insert(ty_id) {
            return true;
        }
        match ty::get(ty_id) {
            ty::Ty::Unknown | ty::Ty::Void | ty::Ty::Null | ty::Ty::Prim(_) => true,
            ty::Ty::Array(elem) => self.type_is_certain_depth(elem, depth + 1, seen),
            ty::Ty::Wildcard { bound, .. } => {
                bound.is_none_or(|b| self.type_is_certain_depth(b, depth + 1, seen))
            }
            ty::Ty::Var(var) => {
                let data = ty::var_data(var);
                if data.is_inference || data.from_enclosing {
                    return false;
                }
                if data.bounds.iter().any(|&b| ty::contains_var(b, var)) {
                    return false;
                }
                data.bounds
                    .iter()
                    .chain(data.lower.iter())
                    .all(|&b| self.type_is_certain_depth(b, depth + 1, seen))
            }
            ty::Ty::Intersection(parts) => parts
                .iter()
                .all(|&p| self.type_is_certain_depth(p, depth + 1, seen)),
            ty::Ty::Class(class_ty) => {
                if self.universe.class_info(&class_ty.name).is_none() {
                    return false;
                }
                let jdk_class =
                    class_ty.name.starts_with("java.") || class_ty.name.starts_with("javax.");
                if !jdk_class && !self.hierarchy_complete(ty_id) {
                    return false;
                }
                class_ty
                    .args
                    .iter()
                    .all(|&a| self.type_is_certain_depth(a, depth + 1, seen))
            }
        }
    }

    pub(super) fn check_new_class_header(
        &mut self,
        new_class: &java_lang::ast::NewClassExpr,
        class_ty: TypeId,
        info: Option<&ClassInfo>,
        qualified: bool,
    ) {
        for segment in &new_class.class_type.segments {
            if let Some(args) = &segment.args {
                for arg in &args.args {
                    if matches!(arg, TypeArgument::Wildcard(_)) {
                        self.report_span(
                            args.lt_token,
                            "unexpected-type",
                            "unexpected type: wildcard is not allowed in new expression".to_owned(),
                        );
                    }
                }
            }
        }
        let Some(info) = info else {
            return;
        };
        let span = new_class.class_type.last_ident().span();
        if !qualified
            && self.in_static
            && !new_class.class_type.segments.is_empty()
            && new_class.class_type.segments.len() == 1
            && let Some((outer_key, _)) = info.key.rsplit_once('.')
            && self
                .universe
                .doc_classes
                .get(outer_key)
                .is_some_and(|outer| outer.inner_nested.contains(&info.name))
        {
            self.report_span(
                span,
                "static-context",
                "non-static variable this cannot be referenced from a static context".to_owned(),
            );
            return;
        }
        if !info.is_abstract && !qualified {
            let mut enclosing_check: Option<(String, String)> = None;
            let inspect = |types: &[crate::model::TypeInfo],
                           index: usize,
                           package: &str|
             -> Option<(String, String)> {
                let ty = &types[index];
                if ty.is_static_type {
                    return None;
                }
                let outer = types
                    .iter()
                    .enumerate()
                    .filter(|(other, candidate)| {
                        *other != index
                            && !candidate.name.starts_with('<')
                            && candidate.span_start <= ty.span_start
                            && ty.span_end <= candidate.span_end
                            && (candidate.span_start < ty.span_start
                                || ty.span_end < candidate.span_end)
                    })
                    .min_by_key(|(_, candidate)| {
                        candidate.span_end.saturating_sub(candidate.span_start)
                    })?;
                let outer_ty = outer.1;
                let outer_name = outer_ty
                    .name
                    .rsplit('.')
                    .next()
                    .unwrap_or(&outer_ty.name)
                    .to_owned();
                let outer_key = if package.is_empty() {
                    outer_name.clone()
                } else {
                    format!("{package}.{outer_name}")
                };
                Some((outer_key, outer_name))
            };
            if let Some(index) = self.model.types.iter().enumerate().position(|(index, _)| {
                crate::semantic::canonical_type_key(self.model, index) == info.key
            }) {
                enclosing_check = inspect(&self.model.types, index, &self.model.package);
            }
            if let Some((outer_key, outer_name)) = enclosing_check {
                let has_instance = self.classes.iter().any(|frame| {
                    frame.key == outer_key
                        || self
                            .universe
                            .is_subtype(frame.self_ty, ty::class(&outer_key, Vec::new()))
                });
                if !has_instance {
                    self.report_span(
                        span,
                        "inner-enclosing",
                        format!(
                            "an enclosing instance that contains {}.{} is required",
                            outer_name, info.name
                        ),
                    );
                }
            }
        }
        let has_body = new_class.body.is_some();
        if info.is_final && has_body {
            self.report_span(
                span,
                "extends-final",
                format!("cannot inherit from final {}", info.name),
            );
        }
        if info.kind == SymbolKind::Enum {
            self.report_span(
                span,
                "instantiate-enum",
                format!("enum types may not be instantiated: {}", info.name),
            );
        }
        if !has_body {
            if info.kind == SymbolKind::Interface {
                self.report_span(
                    span,
                    "instantiate-interface",
                    format!("{} is abstract; cannot be instantiated", info.name),
                );
            } else if info.is_abstract {
                self.report_span(
                    span,
                    "instantiate-abstract",
                    format!("{} is abstract; cannot be instantiated", info.name),
                );
            }
        }
        if let Some(last) = new_class.class_type.segments.last()
            && let Some(args) = &last.args
            && !args.args.is_empty()
        {
            if args.args.len() != info.type_params.len() {
                self.report_span(
                    last.span(),
                    "type-arguments",
                    format!(
                        "wrong number of type arguments: required {}, found {}",
                        info.type_params.len(),
                        args.args.len()
                    ),
                );
            } else {
                let class_arg_types: Vec<TypeId> = ty::class_of(class_ty)
                    .map(|class_ty| class_ty.args.clone())
                    .unwrap_or_default();
                let subst = info.type_vars_subst(&class_arg_types);
                for (index, param) in info.type_params.iter().enumerate() {
                    let Some(&arg_ty) = class_arg_types.get(index) else {
                        continue;
                    };
                    if ty::is_unknown(arg_ty)
                        || matches!(ty::get(arg_ty), ty::Ty::Wildcard { .. })
                        || type_contains_any_var(arg_ty)
                    {
                        continue;
                    }
                    for &bound in &param.bounds {
                        if ty::contains_var(bound, param.var) {
                            continue;
                        }
                        let bound = ty::substitute(bound, &subst);
                        if ty::is_unknown(bound)
                            || type_contains_any_var(bound)
                            || type_has_unresolved_class(self, bound)
                            || !self.type_is_certain(arg_ty)
                            || !self.type_is_certain(bound)
                            || ty::class_name(bound).is_some_and(|name| {
                                name.as_ref() == "java.lang.Object"
                                    || name.as_ref() == "java.lang.Enum"
                            })
                        {
                            continue;
                        }
                        if !self.universe.is_subtype(arg_ty, bound) {
                            let arg_span = match args.args.get(index) {
                                Some(TypeArgument::Type(inner)) => inner.span(),
                                Some(TypeArgument::Wildcard(w)) => w.span,
                                None => last.span(),
                            };
                            let arg_text = Self::type_text(arg_ty);
                            let bound_text = Self::type_text(bound);
                            self.report_span(
                                arg_span,
                                "type-argument-bounds",
                                format!(
                                    "type argument {arg_text} is not within bounds of type-variable {} ({bound_text})",
                                    param.name
                                ),
                            );
                        }
                    }
                }
            }
        }
    }

    pub(super) fn check_unresolved_constructor(
        &mut self,
        new_class: &java_lang::ast::NewClassExpr,
        class_ty: TypeId,
        info: Option<&ClassInfo>,
    ) {
        let Some(info) = info else {
            return;
        };
        if new_class.body.is_some() {
            return;
        }
        if info.kind == SymbolKind::Interface || info.is_abstract {
            self.report_span(
                new_class.class_type.last_ident().span(),
                "instantiate-abstract",
                format!("{} is abstract; cannot be instantiated", info.name),
            );
            return;
        }
        let _ = (class_ty, info);
    }

    pub(super) fn check_anonymous_class(&mut self, anon_key: &str, span: Span) {
        self.check_abstract_implementation(anon_key, span);
    }

    pub(super) fn check_unqualified_field_static(&mut self, field: &ResolvedMember, span: Span) {
        if self.in_static && !field.member.is_static {
            self.report_span(
                span,
                "static-context",
                format!(
                    "non-static variable {} cannot be referenced from a static context",
                    field.member.name
                ),
            );
        }
    }

    pub(super) fn check_resolved_field(
        &mut self,
        member: &ResolvedMember,
        name_span: Span,
        receiver_ty: Option<TypeId>,
        receiver_is_type: bool,
    ) {
        if receiver_is_type && !member.member.is_static {
            self.report_span(
                name_span,
                "static-context",
                format!(
                    "non-static variable {} cannot be referenced from a static context",
                    member.member.name
                ),
            );
            return;
        }
        if !self.member_access_allowed(
            &member.owner_key,
            &member.owner_package,
            &member
                .owner_key
                .rsplit('.')
                .next()
                .unwrap_or(&member.owner_key),
            member.member.visibility,
            &member.member.name,
            receiver_ty,
        ) {
            let owner_name = member
                .owner_key
                .rsplit('.')
                .next()
                .unwrap_or(&member.owner_key)
                .to_owned();
            self.report_access_denied(
                name_span,
                &member.member.name,
                &owner_name,
                member.member.visibility,
            );
        }
    }

    pub(super) fn check_dereference(&mut self, expr: &Expr, receiver_ty: TypeId) {
        if ty::is_unknown(receiver_ty) {
            return;
        }
        if ty::is_primitive(receiver_ty) || ty::is_void(receiver_ty) {
            self.report_expr(
                expr,
                "dereference",
                format!("{} cannot be dereferenced", Self::type_text(receiver_ty)),
            );
        }
    }

    pub(super) fn check_unresolved_field(
        &mut self,
        receiver: &Expr,
        receiver_ty: TypeId,
        field_name: &str,
        field_span: Span,
    ) {
        if ty::is_primitive(receiver_ty) || ty::is_void(receiver_ty) {
            return;
        }
        if !self.receiver_is_known(receiver_ty) {
            return;
        }
        let _ = receiver;
        self.report_span(
            field_span,
            "unresolved-field",
            format!("cannot find symbol: variable {field_name}"),
        );
    }

    pub(super) fn check_chosen_call(
        &mut self,
        method: &ResolvedMember,
        name_span: Span,
        receiver_ty: TypeId,
        receiver_is_type: bool,
        unqualified: bool,
    ) {
        if !method.member.is_constructor()
            && (receiver_is_type || (unqualified && self.in_static))
            && !method.member.is_static
        {
            self.report_span(
                name_span,
                "static-context",
                format!(
                    "non-static method {} cannot be referenced from a static context",
                    method.member.name
                ),
            );
        }
        if !self.member_access_allowed(
            &method.owner_key,
            &method.owner_package,
            &method
                .owner_key
                .rsplit('.')
                .next()
                .unwrap_or(&method.owner_key),
            method.member.visibility,
            &method.member.name,
            if receiver_is_type || unqualified {
                None
            } else {
                Some(receiver_ty)
            },
        ) {
            let owner_name = method
                .owner_key
                .rsplit('.')
                .next()
                .unwrap_or(&method.owner_key)
                .to_owned();
            self.report_access_denied(
                name_span,
                &method.member.name,
                &owner_name,
                method.member.visibility,
            );
        }
    }

    pub(super) fn check_unresolved_call(
        &mut self,
        method: &java_lang::ast::MethodCallExpr,
        receiver_ty: TypeId,
        receiver_is_type: bool,
    ) {
        if ty::is_unknown(receiver_ty) {
            return;
        }
        if !self.type_is_certain(receiver_ty) {
            return;
        }
        if method.receiver.is_none() && self.static_import_from_opaque(&method.method.name) {
            return;
        }
        if ty::is_primitive(receiver_ty) || ty::is_void(receiver_ty) {
            self.check_dereference(
                method
                    .receiver
                    .as_deref()
                    .unwrap_or(&Expr::This(method.method.span())),
                receiver_ty,
            );
            return;
        }
        if receiver_is_type {
            let existing = self.universe.find_members(receiver_ty, &method.method.name);
            if existing
                .iter()
                .any(|member| member.member.is_method() && !member.member.is_static)
            {
                self.report_span(
                    method.method.span(),
                    "static-context",
                    format!(
                        "non-static method {} cannot be referenced from a static context",
                        method.method.name
                    ),
                );
                return;
            }
        }
        let unqualified = method.receiver.is_none();
        if unqualified
            && self
                .imports
                .iter()
                .any(|import| import.is_static && import.is_wildcard)
        {
            return;
        }
        let known = self.receiver_is_known(receiver_ty);
        if !known
            && let Some(name) = ty::class_name(receiver_ty)
            && self.universe.class_info(&name).is_none()
        {
            return;
        }
        let is_array = matches!(ty::get(receiver_ty), ty::Ty::Array(_));
        if !known && !is_array && !ty::is_primitive(receiver_ty) {
            return;
        }
        self.report_span(
            method.method.span(),
            "unresolved-method",
            format!("cannot find symbol: method {}", method.method.name),
        );
    }

    fn candidate_applicable(
        &mut self,
        candidate: &ResolvedMember,
        args: &[Expr],
        arg_types: &[TypeId],
        explicit_count: Option<usize>,
    ) -> Option<bool> {
        if let Some(count) = explicit_count
            && count != candidate.member.type_params.len()
        {
            return Some(false);
        }
        let mut subst: Subst = candidate.class_subst.clone();
        let mut inferred_vars: HashMap<TypeVarId, TypeId> = HashMap::new();
        for param in &candidate.member.type_params {
            let replacement = if explicit_count.is_some() {
                // Explicit type argument values are not resolved here; treat as unknown.
                ty::unknown()
            } else {
                ty::var_type(param.var)
            };
            subst.insert(param.var, replacement);
            if explicit_count.is_none() {
                inferred_vars.insert(param.var, ty::unknown());
            }
        }
        // Simple inference: bind a method type variable directly occurring as a parameter.
        let raw_params = candidate.param_types();
        let raw_params: Vec<TypeId> = raw_params
            .iter()
            .map(|&p| ty::substitute(p, &candidate.class_subst))
            .collect();
        if explicit_count.is_none() {
            for (index, &param) in raw_params.iter().enumerate() {
                let Some(&arg_ty) = arg_types.get(index) else {
                    continue;
                };
                if ty::is_unknown(arg_ty) {
                    continue;
                }
                if let ty::Ty::Var(var) = ty::get(param)
                    && inferred_vars.contains_key(&var)
                    && inferred_vars[&var] == ty::unknown()
                {
                    inferred_vars.insert(var, arg_ty);
                } else if let ty::Ty::Class(param_class) = ty::get(param)
                    && let ty::Ty::Class(arg_class) = ty::get(arg_ty)
                    && param_class.name == arg_class.name
                {
                    for (&param_arg, &arg_arg) in param_class.args.iter().zip(arg_class.args.iter())
                    {
                        if let ty::Ty::Var(var) = ty::get(param_arg)
                            && inferred_vars.contains_key(&var)
                            && inferred_vars[&var] == ty::unknown()
                        {
                            inferred_vars.insert(var, arg_arg);
                        }
                    }
                }
            }
            for (var, value) in &inferred_vars {
                if !ty::is_unknown(*value) {
                    subst.insert(*var, *value);
                }
            }
        }
        let params: Vec<TypeId> = raw_params
            .iter()
            .map(|&p| ty::substitute(p, &subst))
            .collect();
        let varargs = candidate.member.is_varargs;
        if !varargs && params.len() != args.len() {
            return Some(false);
        }
        if varargs && args.len() + 1 < params.len() {
            return Some(false);
        }
        // Check type-variable bounds for inferred variables.
        for param in &candidate.member.type_params {
            let Some(value) = inferred_vars.get(&param.var).copied() else {
                continue;
            };
            if ty::is_unknown(value) {
                continue;
            }
            for bound in &param.bounds {
                let bound = ty::substitute(*bound, &subst);
                if !ty::is_unknown(bound) && !self.universe.is_subtype(value, bound) {
                    return Some(false);
                }
            }
        }
        let mut ok = true;
        for (index, arg_ty) in arg_types.iter().enumerate() {
            let formal = if varargs && index >= params.len().saturating_sub(1) {
                params
                    .last()
                    .and_then(|&p| ty::array_element(p))
                    .unwrap_or_else(ty::unknown)
            } else {
                params.get(index).copied().unwrap_or_else(ty::unknown)
            };
            if ty::is_unknown(formal) {
                continue;
            }
            let formal_capture = matches!(
                ty::get(formal),
                ty::Ty::Var(var) if ty::var_capture_origin(var).is_some()
            );
            if type_contains_any_var(formal) && !formal_capture && !self.type_is_certain(formal) {
                return None;
            }
            if !self.is_assignable_value(args.get(index), *arg_ty, formal) {
                ok = false;
                break;
            }
        }
        Some(ok)
    }

    pub(super) fn check_call_applicability(
        &mut self,
        name: &str,
        is_constructor: bool,
        name_span: Span,
        candidates: &[ResolvedMember],
        args: &[Expr],
        arg_types: &[TypeId],
        explicit_count: Option<usize>,
    ) {
        if candidates.is_empty() {
            return;
        }
        let lambda_arg =
            |index: usize| matches!(args.get(index), Some(Expr::Lambda(_) | Expr::MethodRef(_)));
        if args
            .iter()
            .any(|arg| matches!(arg, Expr::Lambda(_) | Expr::MethodRef(_)))
            && candidates
                .iter()
                .any(|candidate| !candidate.member.type_params.is_empty())
        {
            return;
        }
        for (index, &ty_id) in arg_types.iter().enumerate() {
            if lambda_arg(index) {
                continue;
            }
            if ty::is_unknown(ty_id) || type_contains_any_var(ty_id) {
                self.cert_call_skip += 1;
                return;
            }
            if !self.type_is_certain(ty_id) {
                self.cert_call_skip += 1;
                return;
            }
            if type_contains_wildcard(ty_id) {
                self.cert_call_skip += 1;
                return;
            }
        }
        if !is_constructor {
            let mut imprecise_covariant = false;
            for candidate in candidates {
                let params = candidate.param_types();
                if params.iter().enumerate().any(|(index, &param)| {
                    !lambda_arg(index) && type_has_wildcard_with_non_inference_var(param)
                }) {
                    imprecise_covariant = true;
                    break;
                }
                for (index, &arg_ty) in arg_types.iter().enumerate() {
                    if lambda_arg(index) || !matches!(args.get(index), Some(Expr::MethodCall(_))) {
                        continue;
                    }
                    if let Some(&param) = params.get(index)
                        && param != arg_ty
                        && self.universe.is_subtype(param, arg_ty)
                        && !self.universe.is_subtype(arg_ty, param)
                    {
                        imprecise_covariant = true;
                        break;
                    }
                }
                if imprecise_covariant {
                    break;
                }
            }
            if imprecise_covariant {
                self.cert_call_skip += 1;
                return;
            }
        }
        // Wrong number of explicit type arguments.
        if let Some(count) = explicit_count {
            let any_matching = candidates
                .iter()
                .any(|candidate| candidate.member.type_params.len() == count);
            if !any_matching {
                self.report_span(
                    name_span,
                    "wrong-type-arguments",
                    format!(
                        "{} cannot be applied to given types; wrong number of type arguments",
                        name
                    ),
                );
                return;
            }
        }
        let mut applicable: Vec<&ResolvedMember> = Vec::new();
        let mut saw_unknown = false;
        for candidate in candidates {
            match self.candidate_applicable(candidate, args, arg_types, explicit_count) {
                Some(true) => applicable.push(candidate),
                Some(false) => {}
                None => saw_unknown = true,
            }
        }
        if saw_unknown {
            return;
        }
        if applicable.is_empty() {
            let kind = if is_constructor {
                "constructor"
            } else {
                "method"
            };
            self.report_span(
                name_span,
                if is_constructor {
                    "unresolved-constructor"
                } else {
                    "no-suitable-method"
                },
                format!("no suitable {kind} found for {name}"),
            );
            return;
        }
        let mut maximal: Vec<&ResolvedMember> = Vec::new();
        for candidate in &applicable {
            let candidate_params = candidate.param_types();
            let mut dominated = false;
            for other in &applicable {
                if std::ptr::eq(*candidate, *other) {
                    continue;
                }
                let other_params = other.param_types();
                if params_strictly_more_specific(self, &other_params, &candidate_params) {
                    dominated = true;
                    break;
                }
            }
            if !dominated {
                maximal.push(*candidate);
            }
        }
        if maximal.len() > 1 {
            let _ = applicable;
            let all_closed = maximal.iter().all(|candidate| {
                candidate
                    .param_types()
                    .iter()
                    .all(|&param| !type_has_open_component(param, 0) && self.type_is_certain(param))
            }) && arg_types
                .iter()
                .all(|&arg| !type_has_open_component(arg, 0) && self.type_is_certain(arg));
            if !all_closed {
                return;
            }
            self.report_span(
                name_span,
                "ambiguous-call",
                format!("reference to {name} is ambiguous"),
            );
        }
    }
}

fn params_strictly_more_specific(engine: &mut Engine<'_>, a: &[TypeId], b: &[TypeId]) -> bool {
    if a.len() != b.len() || a.len() != b.len() {
        return false;
    }
    let mut strictly = false;
    for (&ta, &tb) in a.iter().zip(b.iter()) {
        let ta = ty::erase(specificity_type_for_diag(ta));
        let tb = ty::erase(specificity_type_for_diag(tb));
        if ta == tb {
            continue;
        }
        let a_to_b = engine.universe.is_subtype(ta, tb)
            || matches!(
                (ty::prim_of(ta), ty::prim_of(tb)),
                (Some(x), Some(y)) if x.widens_to(y)
            );
        if !a_to_b {
            return false;
        }
        strictly = true;
    }
    strictly
}

fn specificity_type_for_diag(ty_id: TypeId) -> TypeId {
    match ty::get(ty_id) {
        ty::Ty::Var(var) if !ty::is_inference_var(var) => ty::var_bounds(var)
            .into_iter()
            .find(|&bound| bound != ty_id)
            .unwrap_or_else(ty::root_object),
        _ => ty_id,
    }
}

impl Engine<'_> {
    pub(super) fn check_type_ast(&mut self, ty_ast: &Type) {
        let decl_ctx = self.parse_ctx();
        let decl_vars = self.current_type_vars();
        self.check_type_ast_in(ty_ast, &decl_ctx, &decl_vars);
    }

    fn check_header_type_ast(&mut self, ty_ast: &Type) {
        let decl_ctx = self.parse_ctx_without_current_class();
        let decl_vars = self.current_type_vars();
        self.check_type_ast_in(ty_ast, &decl_ctx, &decl_vars);
    }

    fn check_type_ast_in(
        &mut self,
        ty_ast: &Type,
        decl_ctx: &ParseContext,
        decl_vars: &HashMap<String, TypeId>,
    ) {
        match ty_ast {
            Type::Primitive(_) | Type::Void(_) => {}
            Type::Reference(reference) => match reference {
                ReferenceType::TypeVar(_) => {}
                ReferenceType::Array(array) => {
                    self.check_type_ast_in(&array.elem_type, decl_ctx, decl_vars)
                }
                ReferenceType::ClassOrInterfaceType(class) => {
                    let mut prefix = String::new();
                    for segment in &class.path.segments {
                        if !prefix.is_empty() {
                            prefix.push('.');
                        }
                        prefix.push_str(&segment.ident.name);
                        if let Some(args) = &segment.args {
                            for arg in &args.args {
                                match arg {
                                    TypeArgument::Type(inner) => {
                                        if matches!(inner.as_ref(), Type::Primitive(_)) {
                                            self.report_span(
                                                inner.span(),
                                                "unexpected-type",
                                                "unexpected type: required reference, found primitive"
                                                    .to_owned(),
                                            );
                                        }
                                        self.check_type_ast_in(inner, decl_ctx, decl_vars)
                                    }
                                    TypeArgument::Wildcard(wildcard) => {
                                        if let Some(bound) = &wildcard.bound {
                                            match bound {
                                                WildcardBound::Extends(inner)
                                                | WildcardBound::Super(inner) => self
                                                    .check_type_ast_in(inner, decl_ctx, decl_vars),
                                            }
                                        }
                                    }
                                }
                            }
                            if args.args.is_empty() {
                                continue;
                            }
                            if !prefix
                                .chars()
                                .next()
                                .is_some_and(|ch| ch.is_alphabetic() || ch == '_' || ch == '$')
                            {
                                continue;
                            }
                            let ctx = decl_ctx.clone();
                            let key = self.universe.resolve_class_key(&prefix, &ctx);
                            let Some(info) = self.universe.class_info(&key) else {
                                continue;
                            };
                            if info.type_params.is_empty() {
                                self.report_span(
                                    segment.span(),
                                    "type-arguments",
                                    format!("type '{}' does not take type arguments", info.name),
                                );
                                continue;
                            }
                            if args.args.len() != info.type_params.len() {
                                self.report_span(
                                    segment.span(),
                                    "type-arguments",
                                    format!(
                                        "wrong number of type arguments: required {}, found {}",
                                        info.type_params.len(),
                                        args.args.len()
                                    ),
                                );
                                continue;
                            }
                            let empty_vars: &HashMap<String, TypeId> = decl_vars;
                            let mut resolved_args: Vec<TypeId> = Vec::new();
                            for arg in &args.args {
                                let ty_id = match arg {
                                    TypeArgument::Type(inner) => {
                                        self.ast_type_ctx(inner, &ctx, empty_vars)
                                    }
                                    TypeArgument::Wildcard(wildcard) => match &wildcard.bound {
                                        Some(WildcardBound::Extends(inner)) => ty::wildcard(
                                            ty::WildKind::Extends,
                                            Some(self.ast_type_ctx(inner, &ctx, empty_vars)),
                                        ),
                                        Some(WildcardBound::Super(inner)) => ty::wildcard(
                                            ty::WildKind::Super,
                                            Some(self.ast_type_ctx(inner, &ctx, empty_vars)),
                                        ),
                                        None => ty::wildcard(ty::WildKind::Unbounded, None),
                                    },
                                };
                                resolved_args.push(ty_id);
                            }
                            let subst = info.type_vars_subst(&resolved_args);
                            for (index, param) in info.type_params.iter().enumerate() {
                                let Some(&arg_ty) = resolved_args.get(index) else {
                                    continue;
                                };
                                if ty::is_unknown(arg_ty)
                                    || matches!(
                                        ty::get(arg_ty),
                                        ty::Ty::Wildcard { .. } | ty::Ty::Var(_)
                                    )
                                {
                                    continue;
                                }
                                for &bound in &param.bounds {
                                    if ty::contains_var(bound, param.var) {
                                        continue;
                                    }
                                    let bound = ty::substitute(bound, &subst);
                                    if ty::is_unknown(bound)
                                        || type_has_unresolved_class(self, bound)
                                        || !self.type_is_certain(arg_ty)
                                        || !self.type_is_certain(bound)
                                        || ty::class_name(bound).is_some_and(|name| {
                                            name.as_ref() == "java.lang.Object"
                                                || name.as_ref() == "java.lang.Enum"
                                        })
                                    {
                                        continue;
                                    }
                                    if !self.universe.is_subtype(arg_ty, bound) {
                                        let arg_span = match &args.args[index] {
                                            TypeArgument::Type(inner) => inner.span(),
                                            TypeArgument::Wildcard(w) => w.span,
                                        };
                                        let arg_text = Self::type_text(arg_ty);
                                        let bound_text = Self::type_text(bound);
                                        self.report_span(
                                            arg_span,
                                            "type-argument-bounds",
                                            format!(
                                                "type argument {arg_text} is not within bounds of type-variable {} ({bound_text})",
                                                param.name
                                            ),
                                        );
                                    }
                                }
                            }
                        }
                    }
                }
            },
        }
    }

    pub(super) fn check_method_type_arguments(
        &mut self,
        span: Span,
        member: &ResolvedMember,
        method_subst: &Subst,
        explicit: bool,
        arg_types: &[TypeId],
    ) {
        for param in &member.member.type_params {
            if !explicit
                && !member
                    .member
                    .params
                    .iter()
                    .any(|&p| ty::contains_var(p, param.var))
            {
                continue;
            }
            let Some(&actual) = method_subst.get(&param.var) else {
                continue;
            };
            if ty::is_unknown(actual)
                || type_contains_any_var(actual)
                || matches!(ty::get(actual), ty::Ty::Wildcard { .. })
            {
                continue;
            }
            if ty::class_name(actual).is_some_and(|name| name.as_ref() == "java.lang.Object")
                && arg_types.iter().any(|&arg| type_contains_wildcard(arg))
            {
                continue;
            }
            for &bound in &param.bounds {
                if ty::contains_var(bound, param.var) {
                    continue;
                }
                let bound = ty::substitute(bound, &member.class_subst);
                let bound = ty::substitute(bound, method_subst);
                if ty::is_unknown(bound)
                    || type_contains_any_var(bound)
                    || type_has_unresolved_class(self, bound)
                    || !self.type_is_certain(actual)
                    || !self.type_is_certain(bound)
                    || matches!(ty::get(actual), ty::Ty::Var(_))
                    || ty::class_name(bound).is_some_and(|name| {
                        name.as_ref() == "java.lang.Object" || name.as_ref() == "java.lang.Enum"
                    })
                {
                    continue;
                }
                if !self.universe.is_subtype(actual, bound) {
                    let text = Self::type_text(actual);
                    let bound_text = Self::type_text(bound);
                    self.report_span(
                        span,
                        "type-argument-bounds",
                        format!(
                            "type argument {text} is not within bounds of type-variable {} ({bound_text})",
                            param.name
                        ),
                    );
                }
            }
        }
    }

    fn check_throws_clause(&mut self, clause: Option<&ThrowsClause>) {
        let Some(clause) = clause else { return };
        let ctx = ParseContext::new(&self.package, &self.imports, ParseOrigin::Doc);
        let vars = HashMap::new();
        let throwable = ty::class("java.lang.Throwable", Vec::new());
        for ast_ty in &clause.types {
            self.check_type_ast(ast_ty);
            let resolved = self.ast_type_ctx(ast_ty, &ctx, &vars);
            if ty::is_unknown(resolved) {
                continue;
            }
            if self.universe.class_info("java.lang.Throwable").is_none() {
                continue;
            }
            if !self.universe.is_subtype(resolved, throwable) {
                let text = Self::type_text(resolved);
                self.report_span(
                    ast_ty.span(),
                    "incompatible-types",
                    format!(
                        "incompatible types: {text} cannot be converted to java.lang.Throwable"
                    ),
                );
            }
        }
    }

    fn check_modifiers(&mut self, modifiers: &[Modifier], context: &str) {
        let mut seen: HashMap<&'static str, Span> = HashMap::new();
        let mut access: Vec<(&'static str, Span)> = Vec::new();
        for modifier in modifiers {
            let name = match modifier {
                Modifier::Public(span) => {
                    access.push(("public", *span));
                    "public"
                }
                Modifier::Protected(span) => {
                    access.push(("protected", *span));
                    "protected"
                }
                Modifier::Private(span) => {
                    access.push(("private", *span));
                    "private"
                }
                Modifier::Static(_) => "static",
                Modifier::Abstract(_) => "abstract",
                Modifier::Final(_) => "final",
                Modifier::Synchronized(_) => "synchronized",
                Modifier::Native(_) => "native",
                Modifier::Strictfp(_) => "strictfp",
                Modifier::Transient(_) => "transient",
                Modifier::Volatile(_) => "volatile",
                Modifier::Default(_) => "default",
                Modifier::Sealed(_) => "sealed",
                Modifier::NonSealed(_) => "non-sealed",
                Modifier::Annotation(_) => continue,
            };
            let span = modifier.span();
            if seen.insert(name, span).is_some() {
                self.report_span(span, "duplicate-modifier", format!("repeated modifier"));
            }
        }
        if access.len() > 1 {
            self.report_span(
                access[1].1,
                "illegal-modifiers",
                "illegal combination of modifiers".to_owned(),
            );
        }
        let has = |name: &str| seen.contains_key(name);
        if has("sealed") && has("non-sealed") {
            self.report_span(
                seen["non-sealed"],
                "illegal-modifiers",
                "illegal combination of modifiers: sealed and non-sealed".to_owned(),
            );
        }
        match context {
            "METHOD" => {
                let bad = (has("abstract")
                    && (has("final")
                        || has("static")
                        || has("private")
                        || has("native")
                        || has("synchronized")))
                    || (has("default")
                        && (has("static") || has("private") || has("abstract") || has("final")))
                    || (has("native") && has("strictfp"));
                if bad {
                    let span = modifiers.first().map_or(Span::new(0, 0), |m| m.span());
                    self.report_span(
                        span,
                        "illegal-modifiers",
                        "illegal combination of modifiers".to_owned(),
                    );
                }
            }
            "FIELD" => {
                if has("final") && has("volatile") {
                    self.report_span(
                        seen["volatile"],
                        "illegal-modifiers",
                        "illegal combination of modifiers: final and volatile".to_owned(),
                    );
                }
            }
            "CONSTRUCTOR" => {
                if has("synchronized") {
                    self.report_span(
                        seen["synchronized"],
                        "illegal-modifiers",
                        "modifier synchronized not allowed on constructor".to_owned(),
                    );
                }
            }
            _ => {}
        }
    }

    fn valid_annotation_element_type(&mut self, ty_id: TypeId) -> bool {
        if ty::is_primitive(ty_id) {
            return true;
        }
        if let Some(element) = ty::array_element(ty_id) {
            return self.valid_annotation_element_type(element);
        }
        if let Some(class_ty) = ty::class_of(ty_id) {
            if class_ty.name.as_ref() == "java.lang.String"
                || class_ty.name.as_ref() == "java.lang.Class"
            {
                return true;
            }
            if let Some(info) = self.universe.class_info(&class_ty.name) {
                if info.kind == SymbolKind::Enum {
                    return true;
                }
                if self.annotation_types.contains_key(&info.name) {
                    return true;
                }
            }
        }
        matches!(ty::get(ty_id), ty::Ty::Unknown)
    }

    fn has_doc_subtype(&mut self, key: &str) -> bool {
        let entries: Vec<ClassInfo> = self
            .universe
            .doc_classes
            .values()
            .map(|info| (**info).clone())
            .collect();
        for info in entries {
            if info.key == key {
                continue;
            }
            if info
                .superclass
                .and_then(ty::class_name)
                .is_some_and(|name| name.as_ref() == key)
                || info
                    .interfaces
                    .iter()
                    .any(|ty_id| ty::class_name(*ty_id).is_some_and(|n| n.as_ref() == key))
            {
                return true;
            }
            // Direct subtypes nested inside the sealed type count as well.
            if let Some(parent) = info.key.rsplit_once('.').map(|(p, _)| p)
                && parent == key
                && info.superclass.is_some()
            {
                return true;
            }
        }
        false
    }

    fn check_non_sealed_parent(&mut self, key: &str, span: Span) {
        let Some(info) = self.universe.doc_classes.get(key).cloned() else {
            return;
        };
        let mut parents: Vec<TypeId> = Vec::new();
        if let Some(superclass) = info.superclass {
            parents.push(superclass);
        }
        parents.extend(info.interfaces.iter().copied());
        let sealed_parent = parents.into_iter().any(|parent| {
            ty::class_name(parent)
                .and_then(|name| self.universe.class_info(&name))
                .is_some_and(|info| info.is_sealed)
        });
        if !sealed_parent {
            self.report_span(
                span,
                "non-sealed",
                "non-sealed modifier not allowed here".to_owned(),
            );
        }
    }

    fn static_import_from_opaque(&mut self, name: &str) -> bool {
        let imports = self.imports.clone();
        for import in imports.iter() {
            if !import.is_static {
                continue;
            }
            let owner = if import.is_wildcard {
                import.path.strip_suffix(".*")
            } else if import.simple_name == name {
                import.path.rsplit_once('.').map(|(owner, _)| owner)
            } else {
                None
            };
            let Some(owner) = owner else {
                continue;
            };
            if crate::foreign::has_type_fqn(owner) && self.universe.class_info(owner).is_none() {
                return true;
            }
        }
        false
    }

    pub(super) fn check_unresolved_ident(&mut self, ident: &java_lang::Ident) {
        if ident
            .name
            .chars()
            .next()
            .is_some_and(|ch| ch.is_uppercase())
        {
            return;
        }
        if self.imports.iter().any(|import| import.is_wildcard) {
            return;
        }
        if self.static_import_from_opaque(&ident.name) {
            return;
        }
        if self
            .imports
            .iter()
            .any(|import| import.path.contains("lombok"))
        {
            return;
        }
        if self.current_type_vars().contains_key(&ident.name) {
            return;
        }
        if !self.hierarchy_complete(self.current_self_ty()) {
            return;
        }
        if let Some(scope) = self.scopes.last()
            && scope
                .local_classes
                .iter()
                .any(|(name, _)| name == &ident.name)
        {
            return;
        }
        self.report_span(
            ident.span(),
            "unresolved-name",
            format!("cannot find symbol: variable {}", ident.name),
        );
    }

    pub(super) fn check_implicit_super(
        &mut self,
        owner_key: &str,
        has_explicit_call: bool,
        span: Span,
    ) {
        if has_explicit_call {
            return;
        }
        let Some(info) = self.universe.doc_classes.get(owner_key).cloned() else {
            return;
        };
        if info.kind != SymbolKind::Class {
            return;
        }
        let Some(superclass) = info.superclass else {
            return;
        };
        let Some(super_name) = ty::class_name(superclass) else {
            return;
        };
        let Some(parent) = self.universe.class_info(&super_name) else {
            return;
        };
        if parent.kind == SymbolKind::Interface {
            return;
        }
        let constructors: Vec<MemberInfo> = parent
            .members
            .iter()
            .filter(|m| m.is_constructor())
            .cloned()
            .collect();
        if constructors.is_empty() {
            return;
        }
        let zero: Vec<&MemberInfo> = constructors
            .iter()
            .filter(|c| c.params.is_empty() || (c.is_varargs && c.params.len() == 1))
            .collect();
        if zero.is_empty() {
            self.report_span(
                span,
                "no-suitable-constructor",
                format!(
                    "constructor {} cannot be applied to given types",
                    parent.name
                ),
            );
            return;
        }
        let same_nest = owner_key == parent.key
            || self.same_nest(&parent.key)
            || owner_key.starts_with(&format!("{}.", parent.key))
            || parent.key.starts_with(&format!("{}.", owner_key));
        let accessible = zero.iter().any(|ctor| match ctor.visibility {
            Visibility::Public | Visibility::Protected => true,
            Visibility::Package => self.package == parent.package,
            Visibility::Private => same_nest,
        });
        if !accessible {
            let visibility = zero[0].visibility;
            self.report_access_denied(span, &parent.name, &parent.name, visibility);
        }
    }

    fn check_field_forward_refs(&mut self, decls: &[ClassBodyDecl]) {
        let mut declared: Vec<(String, Span, bool)> = Vec::new();
        for decl in decls {
            if let ClassBodyDecl::Field(field) = decl {
                let constant = has_static(&field.modifiers) && has_final(&field.modifiers);
                for declarator in &field.declarators {
                    if let Some(name) = &declarator.name {
                        declared.push((name.name.clone(), name.span(), constant));
                    }
                }
            }
        }
        for (index, decl) in decls.iter().enumerate() {
            let ClassBodyDecl::Field(field) = decl else {
                continue;
            };
            for declarator in &field.declarators {
                let Some(init) = &declarator.initializer else {
                    continue;
                };
                let own_name = declarator
                    .name
                    .as_ref()
                    .map(|name| name.name.as_str())
                    .unwrap_or("");
                if !own_name.is_empty() && !read_ident_spans_of(init, own_name).is_empty() {
                    self.report_span(
                        init.span(),
                        "forward-reference",
                        format!("variable {own_name} might not have been initialized"),
                    );
                }
                let later: Vec<&(String, Span, bool)> = declared
                    .iter()
                    .filter(|(_, span, _)| span.start() > init.span().start())
                    .filter(|(name, _, _)| read_ident_spans_of(init, name).len() > 0)
                    .filter(|(_, _, constant)| !*constant)
                    .collect();
                if !later.is_empty() {
                    self.report_span(
                        init.span(),
                        "forward-reference",
                        "illegal forward reference".to_owned(),
                    );
                }
            }
            let _ = index;
            let _ = field;
        }
    }

    pub(super) fn check_while_false(&mut self, cond: &Expr, body: &Stmt) {
        let mut expr = cond;
        while let Expr::Paren { expr: inner, .. } = expr {
            expr = inner;
        }
        if matches!(expr, Expr::Literal(java_lang::ast::Lit::Bool(b)) if !b.value) {
            self.report_span(
                body.span(),
                "unreachable",
                "unreachable statement".to_owned(),
            );
        }
    }

    pub(super) fn check_switch_selector(&mut self, span: Span, selector_ty: TypeId) {
        if ty::is_unknown(selector_ty) {
            return;
        }
        if ty::is_null(selector_ty) {
            self.report_span(
                span,
                "incompatible-types",
                "incompatible types: <nulltype> cannot be converted to a switch selector type"
                    .to_owned(),
            );
            return;
        }
        if let Some(prim) = ty::prim_of(self.unbox(selector_ty))
            && matches!(
                prim,
                Prim::Long | Prim::Float | Prim::Double | Prim::Boolean
            )
        {
            self.report_span(
                span,
                "switch-selector",
                "primitive patterns are a preview feature and are disabled by default.".to_owned(),
            );
        }
    }

    pub(super) fn process_switch_case_label(
        &mut self,
        case: &SwitchCase,
        selector_ty: TypeId,
        state: &mut SwitchState,
    ) {
        let class_ty = ty::class_of(selector_ty);
        let info = class_ty
            .as_ref()
            .and_then(|class_ty| self.universe.class_info(&class_ty.name));
        let is_enum = info
            .as_ref()
            .is_some_and(|info| info.kind == SymbolKind::Enum);
        let is_string =
            ty::class_name(selector_ty).is_some_and(|name| name.as_ref() == "java.lang.String");
        let unboxed_prim = ty::prim_of(self.unbox(selector_ty));
        let is_integral = matches!(
            unboxed_prim,
            Some(Prim::Byte | Prim::Short | Prim::Char | Prim::Int)
        );
        match case {
            SwitchCase::Default { default_span } => {
                if state.has_default {
                    self.report_span(
                        *default_span,
                        "duplicate-default",
                        "duplicate default label".to_owned(),
                    );
                }
                state.has_default = true;
            }
            SwitchCase::CaseNullDefault {
                null_span,
                default_span,
                ..
            } => {
                if ty::is_primitive(selector_ty) {
                    self.report_span(
                        *null_span,
                        "case-type",
                        "incompatible types: null cannot be converted".to_owned(),
                    );
                }
                if state.has_default {
                    self.report_span(
                        *default_span,
                        "duplicate-default",
                        "duplicate default label".to_owned(),
                    );
                }
                state.has_default = true;
                if !state.names.insert("null".to_owned()) {
                    self.report_span(
                        *null_span,
                        "duplicate-case",
                        "duplicate case label".to_owned(),
                    );
                }
            }
            SwitchCase::CaseNull { null_span, .. } => {
                if ty::is_primitive(selector_ty) {
                    self.report_span(
                        *null_span,
                        "case-type",
                        "incompatible types: null cannot be converted".to_owned(),
                    );
                }
                if !state.names.insert("null".to_owned()) {
                    self.report_span(
                        *null_span,
                        "duplicate-case",
                        "duplicate case label".to_owned(),
                    );
                }
            }
            SwitchCase::CaseValues { values, .. } => {
                for value in values {
                    if is_enum {
                        let name = match value {
                            Expr::Ident(ident) => ident.name.clone(),
                            other => {
                                let value_ty = self.infer_expr(other, None);
                                let same_enum = ty::class_name(value_ty).is_some_and(|name| {
                                    ty::class_name(selector_ty).is_some_and(|target| target == name)
                                });
                                if !same_enum {
                                    if !ty::is_unknown(value_ty) {
                                        let text = Self::type_text(value_ty);
                                        let target = Self::type_text(selector_ty);
                                        self.report_span(
                                            other.span(),
                                            "case-type",
                                            format!(
                                                "incompatible types: {text} cannot be converted to {target}"
                                            ),
                                        );
                                    }
                                    continue;
                                }
                                match other {
                                    Expr::FieldAccess(access) => access.field.name.clone(),
                                    _ => continue,
                                }
                            }
                        };
                        let field = self
                            .universe
                            .find_members(selector_ty, &name)
                            .into_iter()
                            .find(|m| m.member.is_field());
                        match field {
                            Some(field) => {
                                self.record_field(
                                    &name,
                                    (value.span().start(), value.span().end()),
                                    &field,
                                );
                                if !state.names.insert(name.clone()) {
                                    self.report_span(
                                        value.span(),
                                        "duplicate-case",
                                        format!("duplicate case label: {name}"),
                                    );
                                }
                            }
                            None => {
                                self.report_span(
                                    value.span(),
                                    "unresolved-name",
                                    format!("cannot find symbol: variable {name}"),
                                );
                            }
                        }
                    } else {
                        if self.expr_is_non_constant_case_label(value) {
                            self.report_span(
                                value.span(),
                                "constant-expression",
                                "constant expression required".to_owned(),
                            );
                            continue;
                        }
                        let value_ty = self.infer_expr(value, None);
                        if ty::is_unknown(value_ty) {
                            continue;
                        }
                        if is_integral {
                            if !self.is_assignable_value(Some(value), value_ty, selector_ty) {
                                let text = Self::type_text(value_ty);
                                let target = Self::type_text(selector_ty);
                                self.report_span(
                                    value.span(),
                                    "case-type",
                                    format!(
                                        "incompatible types: {text} cannot be converted to {target}"
                                    ),
                                );
                            } else if let Expr::Literal(lit) = value {
                                let key = match lit {
                                    java_lang::ast::Lit::Int(int) => {
                                        format!("int:{}", int.value)
                                    }
                                    java_lang::ast::Lit::Char(ch) => {
                                        format!("char:{}", ch.value)
                                    }
                                    _ => format!("{lit:?}"),
                                };
                                if !state.names.insert(key) {
                                    self.report_span(
                                        value.span(),
                                        "duplicate-case",
                                        "duplicate case label".to_owned(),
                                    );
                                }
                            }
                        } else if is_string {
                            if let Expr::Literal(java_lang::ast::Lit::Str(text_lit)) = value {
                                let key = format!("str:{}", text_lit.value);
                                if !state.names.insert(key) {
                                    self.report_span(
                                        value.span(),
                                        "duplicate-case",
                                        "duplicate case label".to_owned(),
                                    );
                                }
                            }
                            if !ty::class_name(value_ty)
                                .is_some_and(|name| name.as_ref() == "java.lang.String")
                            {
                                let text = Self::type_text(value_ty);
                                self.report_span(
                                    value.span(),
                                    "case-type",
                                    format!(
                                        "incompatible types: {text} cannot be converted to java.lang.String"
                                    ),
                                );
                            }
                        } else if matches!(
                            unboxed_prim,
                            Some(Prim::Long | Prim::Float | Prim::Double | Prim::Boolean)
                        ) {
                            // already reported on the selector
                        }
                    }
                }
            }
            SwitchCase::CasePattern {
                pattern,
                guard,
                case_span,
            } => {
                let ctx = self.parse_ctx();
                let vars = self.current_type_vars();
                let (pat_ty, is_record_pattern) = match pattern {
                    Pattern::TypePattern(tp) => {
                        (Some(self.ast_type_ctx(&tp.ty, &ctx, &vars)), false)
                    }
                    Pattern::RecordPattern(rp) => {
                        (Some(self.ast_type_ctx(&rp.record_type, &ctx, &vars)), true)
                    }
                    Pattern::Unnamed(_) => (None, false),
                };
                if pat_ty.is_none() {
                    state.covers_all = true;
                }
                if let Some(pat_ty) = pat_ty {
                    let _ = is_record_pattern;
                    if !ty::is_unknown(pat_ty)
                        && !ty::is_unknown(selector_ty)
                        && self.universe.is_subtype(selector_ty, pat_ty)
                    {
                        state.covers_all = true;
                    }
                    if !ty::is_unknown(pat_ty)
                        && !ty::is_unknown(selector_ty)
                        && !self.is_castable(selector_ty, pat_ty)
                    {
                        self.report_span(
                            pattern.span(),
                            "case-type",
                            "incompatible types: pattern type is incompatible with selector"
                                .to_owned(),
                        );
                    }
                    if guard.as_ref().is_none()
                        && !ty::is_unknown(pat_ty)
                        && ty::class_of(pat_ty)
                            .and_then(|c| self.universe.class_info(&c.name))
                            .is_some()
                    {
                        let dominated = !is_record_pattern
                            && state.pattern_types.iter().any(|&prev| {
                                !ty::is_unknown(prev) && self.universe.is_subtype(pat_ty, prev)
                            });
                        if dominated {
                            self.report_span(
                                case_span.join(pattern.span()),
                                "dominated-case",
                                "this case label is dominated by a preceding case label".to_owned(),
                            );
                        }
                        if !is_record_pattern {
                            state.pattern_types.push(pat_ty);
                        }
                    }
                }
            }
        }
    }

    pub(super) fn check_switch_expr_exhaustive(
        &mut self,
        switch: &java_lang::ast::SwitchExpr,
        selector_ty: TypeId,
        state: &SwitchState,
    ) {
        if state.has_default || ty::is_unknown(selector_ty) {
            return;
        }
        if ty::is_null(selector_ty) {
            return;
        }
        let is_string =
            ty::class_name(selector_ty).is_some_and(|name| name.as_ref() == "java.lang.String");
        if is_string {
            self.report_span(
                switch.span(),
                "not-exhaustive",
                "the switch expression does not cover all possible input values".to_owned(),
            );
            return;
        }
        let unboxed_prim = ty::prim_of(self.unbox(selector_ty));
        if matches!(
            unboxed_prim,
            Some(Prim::Byte | Prim::Short | Prim::Char | Prim::Int)
        ) {
            self.report_span(
                switch.span(),
                "not-exhaustive",
                "the switch expression does not cover all possible input values".to_owned(),
            );
            return;
        }
        let Some(class_ty) = ty::class_of(selector_ty) else {
            return;
        };
        let Some(info) = self.universe.class_info(&class_ty.name) else {
            return;
        };
        if info.kind == SymbolKind::Enum {
            let constants = self
                .enum_constants
                .get(&class_ty.name.to_string())
                .cloned()
                .unwrap_or_else(|| {
                    info.members
                        .iter()
                        .filter(|m| {
                            m.kind == SymbolKind::Field
                                && m.is_static
                                && m.visibility == Visibility::Public
                                && ty::class_name(m.return_type)
                                    .is_some_and(|name| name == class_ty.name)
                        })
                        .map(|m| m.name.clone())
                        .collect()
                });
            let missing = constants.iter().any(|name| !state.names.contains(name));
            if missing {
                self.report_span(
                    switch.span(),
                    "not-exhaustive",
                    "the switch expression does not cover all possible input values".to_owned(),
                );
            }
            return;
        }
        let is_object = class_ty.name.as_ref() == "java.lang.Object";
        let is_unsealed_open = info.kind == SymbolKind::Class
            && !info.is_final
            && !info.is_sealed
            && !state.covers_all;
        if (is_object || is_unsealed_open) && !state.covers_all {
            self.report_span(
                switch.span(),
                "not-exhaustive",
                "the switch expression does not cover all possible input values".to_owned(),
            );
        }
    }
}

#[derive(Default)]
pub(super) struct SwitchState {
    has_default: bool,
    names: HashSet<String>,
    pattern_types: Vec<TypeId>,
    covers_all: bool,
}

struct ExcContext {
    start: usize,
    end: usize,
    throws: Vec<TypeId>,
    opaque: bool,
}

struct CatchRegion {
    start: usize,
    end: usize,
    catch_type: TypeId,
    block_start: usize,
}

fn collect_constructs(unit: &CompilationUnit, tries: &mut Vec<TryStmt>, lambdas: &mut Vec<Span>) {
    match &unit.kind {
        java_lang::ast::CompilationUnitKind::Ordinary { type_decls, .. } => {
            for decl in type_decls {
                constructs_type_decl(decl, tries, lambdas);
            }
        }
        java_lang::ast::CompilationUnitKind::Compact(compact) => {
            for member in &compact.members {
                constructs_class_body_decl(member, tries, lambdas);
            }
        }
        _ => {}
    }
}

fn constructs_type_decl(decl: &TypeDecl, tries: &mut Vec<TryStmt>, lambdas: &mut Vec<Span>) {
    match decl {
        TypeDecl::Class(c) => {
            for member in &c.body.declarations {
                constructs_class_body_decl(member, tries, lambdas);
            }
        }
        TypeDecl::Interface(i) => {
            for member in &i.body.members {
                match member {
                    InterfaceMemberDecl::Method(m) => {
                        if let Some(body) = &m.body {
                            constructs_block(body, tries, lambdas);
                        }
                    }
                    InterfaceMemberDecl::Field(f) => constructs_field(f, tries, lambdas),
                    InterfaceMemberDecl::Class(c) => {
                        constructs_type_decl(&TypeDecl::Class(c.clone()), tries, lambdas)
                    }
                    InterfaceMemberDecl::Interface(inner) => {
                        constructs_type_decl(&TypeDecl::Interface(inner.clone()), tries, lambdas)
                    }
                    InterfaceMemberDecl::Enum(e) => {
                        constructs_type_decl(&TypeDecl::Enum(e.clone()), tries, lambdas)
                    }
                    InterfaceMemberDecl::Record(r) => {
                        constructs_type_decl(&TypeDecl::Record(r.clone()), tries, lambdas)
                    }
                    InterfaceMemberDecl::AnnotationInterface(a) => {
                        constructs_type_decl(&TypeDecl::AnnotationType(a.clone()), tries, lambdas)
                    }
                    _ => {}
                }
            }
        }
        TypeDecl::Enum(e) => {
            for constant in &e.body.constants {
                for arg in &constant.args {
                    constructs_expr(arg, tries, lambdas);
                }
                if let Some(body) = &constant.body {
                    for member in &body.declarations {
                        constructs_class_body_decl(member, tries, lambdas);
                    }
                }
            }
            for member in &e.body.members {
                constructs_class_body_decl(member, tries, lambdas);
            }
        }
        TypeDecl::Record(r) => {
            for member in &r.body.members {
                match member {
                    RecordBodyDecl::Field(f) => constructs_field(f, tries, lambdas),
                    RecordBodyDecl::Method(m) => {
                        if let Some(body) = &m.body {
                            constructs_block(body, tries, lambdas);
                        }
                    }
                    RecordBodyDecl::Constructor(c) => {
                        constructs_constructor_body(&c.body, tries, lambdas);
                    }
                    RecordBodyDecl::CompactConstructor(c) => {
                        constructs_constructor_body(&c.body, tries, lambdas);
                    }
                    RecordBodyDecl::InstanceInit(i) => constructs_block(&i.block, tries, lambdas),
                    RecordBodyDecl::StaticInit(i) => constructs_block(&i.block, tries, lambdas),
                    RecordBodyDecl::Class(c) => {
                        constructs_type_decl(&TypeDecl::Class(c.clone()), tries, lambdas)
                    }
                    RecordBodyDecl::Interface(i) => {
                        constructs_type_decl(&TypeDecl::Interface(i.clone()), tries, lambdas)
                    }
                    RecordBodyDecl::Enum(e) => {
                        constructs_type_decl(&TypeDecl::Enum(e.clone()), tries, lambdas)
                    }
                    RecordBodyDecl::Record(r) => {
                        constructs_type_decl(&TypeDecl::Record(r.clone()), tries, lambdas)
                    }
                    _ => {}
                }
            }
        }
        TypeDecl::AnnotationType(a) => {
            for member in &a.body.members {
                match member {
                    java_lang::ast::AnnotationInterfaceMember::Field(f) => {
                        constructs_field(f, tries, lambdas)
                    }
                    java_lang::ast::AnnotationInterfaceMember::Class(c) => {
                        constructs_type_decl(&TypeDecl::Class(c.clone()), tries, lambdas)
                    }
                    _ => {}
                }
            }
        }
        TypeDecl::Empty(_) => {}
    }
}

fn constructs_field(field: &FieldDecl, tries: &mut Vec<TryStmt>, lambdas: &mut Vec<Span>) {
    for declarator in &field.declarators {
        if let Some(init) = &declarator.initializer {
            constructs_expr(init, tries, lambdas);
        }
    }
}

fn constructs_class_body_decl(
    decl: &ClassBodyDecl,
    tries: &mut Vec<TryStmt>,
    lambdas: &mut Vec<Span>,
) {
    match decl {
        ClassBodyDecl::Field(f) => constructs_field(f, tries, lambdas),
        ClassBodyDecl::Method(m) => {
            if let Some(body) = &m.body {
                constructs_block(body, tries, lambdas);
            }
        }
        ClassBodyDecl::Constructor(c) => constructs_constructor_body(&c.body, tries, lambdas),
        ClassBodyDecl::StaticInit(i) => constructs_block(&i.block, tries, lambdas),
        ClassBodyDecl::InstanceInit(i) => constructs_block(&i.block, tries, lambdas),
        ClassBodyDecl::Class(c) => {
            constructs_type_decl(&TypeDecl::Class(c.clone()), tries, lambdas)
        }
        ClassBodyDecl::Interface(i) => {
            constructs_type_decl(&TypeDecl::Interface(i.clone()), tries, lambdas)
        }
        ClassBodyDecl::Enum(e) => constructs_type_decl(&TypeDecl::Enum(e.clone()), tries, lambdas),
        ClassBodyDecl::Record(r) => {
            constructs_type_decl(&TypeDecl::Record(r.clone()), tries, lambdas)
        }
        ClassBodyDecl::AnnotationType(a) => {
            constructs_type_decl(&TypeDecl::AnnotationType(a.clone()), tries, lambdas)
        }
        ClassBodyDecl::Empty(_) => {}
    }
}

fn constructs_constructor_body(
    body: &java_lang::ast::ConstructorBody,
    tries: &mut Vec<TryStmt>,
    lambdas: &mut Vec<Span>,
) {
    if let Some(call) = &body.explicit_constructor_call {
        match call {
            java_lang::ast::ExplicitConstructorCall::This { args, .. }
            | java_lang::ast::ExplicitConstructorCall::Super { args, .. } => {
                for arg in args {
                    constructs_expr(arg, tries, lambdas);
                }
            }
            java_lang::ast::ExplicitConstructorCall::SuperFromExpr { target, args, .. } => {
                constructs_expr(target, tries, lambdas);
                for arg in args {
                    constructs_expr(arg, tries, lambdas);
                }
            }
        }
    }
    for stmt in &body.stmts {
        constructs_stmt(stmt, tries, lambdas);
    }
}

fn constructs_block(block: &Block, tries: &mut Vec<TryStmt>, lambdas: &mut Vec<Span>) {
    for stmt in &block.stmts {
        constructs_stmt(stmt, tries, lambdas);
    }
}

fn constructs_local_decl(
    decl: &LocalVarDeclStmt,
    tries: &mut Vec<TryStmt>,
    lambdas: &mut Vec<Span>,
) {
    for declarator in &decl.declarators {
        if let Some(init) = &declarator.initializer {
            constructs_expr(init, tries, lambdas);
        }
    }
}

fn constructs_stmt(stmt: &Stmt, tries: &mut Vec<TryStmt>, lambdas: &mut Vec<Span>) {
    match stmt {
        Stmt::Empty(_) | Stmt::Break(_) | Stmt::Continue(_) => {}
        Stmt::Block(block) => constructs_block(block, tries, lambdas),
        Stmt::Labeled(labeled) => constructs_stmt(&labeled.stmt, tries, lambdas),
        Stmt::Expr(expr_stmt) => constructs_expr(&expr_stmt.expr, tries, lambdas),
        Stmt::LocalVarDecl(decl) => constructs_local_decl(decl, tries, lambdas),
        Stmt::If(if_stmt) => {
            constructs_expr(&if_stmt.cond, tries, lambdas);
            constructs_stmt(&if_stmt.then_stmt, tries, lambdas);
            if let Some((_, else_stmt)) = &if_stmt.else_clause {
                constructs_stmt(else_stmt, tries, lambdas);
            }
        }
        Stmt::Assert(assert_stmt) => {
            constructs_expr(&assert_stmt.cond, tries, lambdas);
            if let Some((_, detail)) = &assert_stmt.detail {
                constructs_expr(detail, tries, lambdas);
            }
        }
        Stmt::Switch(switch_stmt) => {
            constructs_expr(&switch_stmt.selector, tries, lambdas);
            for group in &switch_stmt.cases {
                for label in &group.labels {
                    constructs_switch_case(label, tries, lambdas);
                }
                for inner in &group.stmts {
                    constructs_stmt(inner, tries, lambdas);
                }
            }
        }
        Stmt::While(while_stmt) => {
            constructs_expr(&while_stmt.cond, tries, lambdas);
            constructs_stmt(&while_stmt.body, tries, lambdas);
        }
        Stmt::DoWhile(do_while) => {
            constructs_stmt(&do_while.body, tries, lambdas);
            constructs_expr(&do_while.cond, tries, lambdas);
        }
        Stmt::For(for_stmt) => {
            match &for_stmt.init {
                ForInit::Exprs(exprs) => {
                    for expr in exprs {
                        constructs_expr(expr, tries, lambdas);
                    }
                }
                ForInit::LocalVarDecl(decl) => constructs_local_decl(decl, tries, lambdas),
            }
            if let Some(cond) = &for_stmt.cond {
                constructs_expr(cond, tries, lambdas);
            }
            for update in &for_stmt.update {
                constructs_expr(update, tries, lambdas);
            }
            constructs_stmt(&for_stmt.body, tries, lambdas);
        }
        Stmt::EnhancedFor(enhanced) => {
            constructs_local_decl(&enhanced.var_decl, tries, lambdas);
            constructs_expr(&enhanced.iterable, tries, lambdas);
            constructs_stmt(&enhanced.body, tries, lambdas);
        }
        Stmt::Return(return_stmt) => {
            if let Some(value) = &return_stmt.value {
                constructs_expr(value, tries, lambdas);
            }
        }
        Stmt::Throw(throw_stmt) => constructs_expr(&throw_stmt.expr, tries, lambdas),
        Stmt::Synchronized(sync_stmt) => {
            constructs_expr(&sync_stmt.lock, tries, lambdas);
            constructs_block(&sync_stmt.body, tries, lambdas);
        }
        Stmt::Try(try_stmt) => {
            tries.push(try_stmt.clone());
            match try_stmt {
                TryStmt::Basic {
                    block,
                    catches,
                    finally_block,
                    ..
                } => {
                    constructs_block(block, tries, lambdas);
                    for catch in catches {
                        constructs_block(&catch.block, tries, lambdas);
                    }
                    if let Some((_, finally)) = finally_block {
                        constructs_block(finally, tries, lambdas);
                    }
                }
                TryStmt::TryWithResources {
                    resources,
                    block,
                    catches,
                    finally_block,
                    ..
                } => {
                    for resource in resources {
                        if let TryResource::Decl(decl) = resource {
                            constructs_local_decl(decl, tries, lambdas);
                        }
                    }
                    constructs_block(block, tries, lambdas);
                    for catch in catches {
                        constructs_block(&catch.block, tries, lambdas);
                    }
                    if let Some((_, finally)) = finally_block {
                        constructs_block(finally, tries, lambdas);
                    }
                }
            }
        }
        Stmt::Yield(yield_stmt) => constructs_expr(&yield_stmt.value, tries, lambdas),
        Stmt::ClassDecl(decl) => constructs_type_decl(decl, tries, lambdas),
    }
}

fn constructs_switch_case(case: &SwitchCase, tries: &mut Vec<TryStmt>, lambdas: &mut Vec<Span>) {
    if let SwitchCase::CaseValues { values, .. } = case {
        for value in values {
            constructs_expr(value, tries, lambdas);
        }
    }
    if let SwitchCase::CasePattern { guard, .. } = case
        && let Some(guard) = guard.as_ref()
    {
        constructs_expr(&guard.expr, tries, lambdas);
    }
}

fn constructs_expr(expr: &Expr, tries: &mut Vec<TryStmt>, lambdas: &mut Vec<Span>) {
    match expr {
        Expr::Literal(_) | Expr::Ident(_) | Expr::This(_) | Expr::Super(_) => {}
        Expr::Paren { expr, .. } => constructs_expr(expr, tries, lambdas),
        Expr::ClassLit { .. } => {}
        Expr::FieldAccess(access) => constructs_expr(&access.target, tries, lambdas),
        Expr::MethodCall(call) => {
            if let Some(receiver) = &call.receiver {
                constructs_expr(receiver, tries, lambdas);
            }
            for arg in &call.args {
                constructs_expr(arg, tries, lambdas);
            }
        }
        Expr::ArrayAccess(access) => {
            constructs_expr(&access.array, tries, lambdas);
            constructs_expr(&access.index, tries, lambdas);
        }
        Expr::MethodRef(method_ref) => {
            if let java_lang::ast::MethodRefTarget::Expr(target) = &method_ref.target {
                constructs_expr(target, tries, lambdas);
            }
        }
        Expr::ArrayNew(array) => {
            for dim in &array.dim_exprs {
                constructs_expr(&dim.expr, tries, lambdas);
            }
            if let Some(init) = &array.initializer {
                for element in &init.elements {
                    constructs_expr(element, tries, lambdas);
                }
            }
        }
        Expr::Cast(cast) => constructs_expr(&cast.expr, tries, lambdas),
        Expr::Binary(binary) => {
            constructs_expr(&binary.left, tries, lambdas);
            constructs_expr(&binary.right, tries, lambdas);
        }
        Expr::Unary(unary) => constructs_expr(&unary.expr, tries, lambdas),
        Expr::Instanceof(instanceof) => constructs_expr(&instanceof.expr, tries, lambdas),
        Expr::Assign(assign) => {
            match &assign.target {
                AssignTarget::FieldAccess(access) => {
                    constructs_expr(&access.target, tries, lambdas)
                }
                AssignTarget::ArrayAccess(access) => {
                    constructs_expr(&access.array, tries, lambdas);
                    constructs_expr(&access.index, tries, lambdas);
                }
                AssignTarget::Ident(_) => {}
            }
            constructs_expr(&assign.value, tries, lambdas);
        }
        Expr::Conditional(conditional) => {
            constructs_expr(&conditional.cond, tries, lambdas);
            constructs_expr(&conditional.then_expr, tries, lambdas);
            constructs_expr(&conditional.else_expr, tries, lambdas);
        }
        Expr::Lambda(lambda) => {
            lambdas.push(lambda.span);
            match &lambda.body {
                LambdaBody::Expr(body) => constructs_expr(body, tries, lambdas),
                LambdaBody::Block(block) => constructs_block(block, tries, lambdas),
            }
        }
        Expr::Switch(switch) => {
            constructs_expr(&switch.selector, tries, lambdas);
            for arm in &switch.cases {
                match arm {
                    SwitchArm::Expr(case, _, body) => {
                        constructs_switch_case(case, tries, lambdas);
                        constructs_expr(body, tries, lambdas);
                    }
                    SwitchArm::Block(case, _, block) => {
                        constructs_switch_case(case, tries, lambdas);
                        constructs_block(block, tries, lambdas);
                    }
                    SwitchArm::Throw(case, _, body) => {
                        constructs_switch_case(case, tries, lambdas);
                        constructs_expr(body, tries, lambdas);
                    }
                    SwitchArm::Colon(case, stmts) => {
                        constructs_switch_case(case, tries, lambdas);
                        for stmt in stmts {
                            constructs_stmt(stmt, tries, lambdas);
                        }
                    }
                }
            }
        }
        Expr::NewClass(new_class) => {
            for arg in &new_class.args {
                constructs_expr(arg, tries, lambdas);
            }
            if let Some(body) = &new_class.body {
                for member in &body.declarations {
                    constructs_class_body_decl(member, tries, lambdas);
                }
            }
        }
        Expr::ArrayInit(init) => {
            for element in &init.elements {
                constructs_expr(element, tries, lambdas);
            }
        }
    }
}

fn collect_implicit_super_calls(
    unit: &CompilationUnit,
    package: &str,
    out: &mut Vec<(Span, String, Vec<Type>)>,
) {
    fn key_of(name: &str, enclosing: Option<&str>, package: &str) -> String {
        if let Some(outer) = enclosing {
            format!("{outer}.{name}")
        } else if package.is_empty() {
            name.to_owned()
        } else {
            format!("{package}.{name}")
        }
    }
    fn walk_type(
        decl: &TypeDecl,
        enclosing: Option<&str>,
        package: &str,
        out: &mut Vec<(Span, String, Vec<Type>)>,
    ) {
        let (name, key, members_kind) = match decl {
            TypeDecl::Class(c) => (
                c.name.name.as_str(),
                key_of(&c.name.name, enclosing, package),
                Some(0),
            ),
            TypeDecl::Interface(i) => {
                let _ = i;
                return;
            }
            TypeDecl::Enum(e) => (
                e.name.name.as_str(),
                key_of(&e.name.name, enclosing, package),
                Some(1),
            ),
            TypeDecl::Record(r) => (
                r.name.name.as_str(),
                key_of(&r.name.name, enclosing, package),
                Some(2),
            ),
            _ => return,
        };
        if members_kind == Some(0)
            && let TypeDecl::Class(c) = decl
        {
            let mut has_ctor = false;
            for member in &c.body.declarations {
                match member {
                    ClassBodyDecl::Constructor(ctor) => {
                        has_ctor = true;
                        if ctor.body.explicit_constructor_call.is_none() {
                            let throws_ast = ctor
                                .throws_clause
                                .as_ref()
                                .map(|clause| clause.types.clone())
                                .unwrap_or_default();
                            out.push((ctor.name.span(), key.clone(), throws_ast));
                        }
                    }
                    ClassBodyDecl::Class(inner) => {
                        walk_type(&TypeDecl::Class(inner.clone()), Some(&key), package, out)
                    }
                    ClassBodyDecl::Interface(inner) => walk_type(
                        &TypeDecl::Interface(inner.clone()),
                        Some(&key),
                        package,
                        out,
                    ),
                    ClassBodyDecl::Enum(inner) => {
                        walk_type(&TypeDecl::Enum(inner.clone()), Some(&key), package, out)
                    }
                    ClassBodyDecl::Record(inner) => {
                        walk_type(&TypeDecl::Record(inner.clone()), Some(&key), package, out)
                    }
                    _ => {}
                }
            }
            if !has_ctor {
                out.push((c.name.span(), key.clone(), Vec::new()));
            }
        } else if members_kind == Some(1)
            && let TypeDecl::Enum(e) = decl
        {
            for member in &e.body.members {
                match member {
                    ClassBodyDecl::Class(inner) => {
                        walk_type(&TypeDecl::Class(inner.clone()), Some(&key), package, out)
                    }
                    _ => {}
                }
            }
        } else if members_kind == Some(2)
            && let TypeDecl::Record(r) = decl
        {
            for member in &r.body.members {
                match member {
                    RecordBodyDecl::Constructor(ctor)
                        if ctor.body.explicit_constructor_call.is_none() =>
                    {
                        let throws_ast = ctor
                            .throws_clause
                            .as_ref()
                            .map(|clause| clause.types.clone())
                            .unwrap_or_default();
                        out.push((ctor.name.span(), key.clone(), throws_ast));
                    }
                    RecordBodyDecl::Class(inner) => {
                        walk_type(&TypeDecl::Class(inner.clone()), Some(&key), package, out)
                    }
                    _ => {}
                }
            }
        }
        let _ = name;
    }
    match &unit.kind {
        java_lang::ast::CompilationUnitKind::Ordinary { type_decls, .. } => {
            for decl in type_decls {
                walk_type(decl, None, package, out);
            }
        }
        _ => {}
    }
}

pub(super) fn is_statement_expression(expr: &Expr) -> bool {
    match expr {
        Expr::Paren { expr, .. } => is_statement_expression(expr),
        Expr::MethodCall(_) | Expr::Assign(_) | Expr::NewClass(_) => true,
        Expr::Unary(unary) => matches!(
            unary.op,
            java_lang::ast::UnaryOp::PreInc
                | java_lang::ast::UnaryOp::PostInc
                | java_lang::ast::UnaryOp::PreDec
                | java_lang::ast::UnaryOp::PostDec
        ),
        _ => false,
    }
}

pub(super) fn block_completes_normally(block: &Block) -> bool {
    match block.stmts.last() {
        None => true,
        Some(stmt) => stmt_completes_normally(stmt),
    }
}

fn stmt_breaks_switch(stmt: &Stmt) -> bool {
    match stmt {
        Stmt::Break(jump) => jump.label.is_none(),
        Stmt::Block(block) => block.stmts.iter().any(stmt_breaks_switch),
        Stmt::If(if_stmt) => {
            stmt_breaks_switch(&if_stmt.then_stmt)
                || if_stmt
                    .else_clause
                    .as_ref()
                    .is_some_and(|(_, s)| stmt_breaks_switch(s))
        }
        Stmt::Labeled(labeled) => stmt_breaks_switch(&labeled.stmt),
        Stmt::Synchronized(sync) => sync.body.stmts.iter().any(stmt_breaks_switch),
        Stmt::Try(t) => match t {
            TryStmt::Basic {
                block,
                catches,
                finally_block,
                ..
            } => {
                block.stmts.iter().any(stmt_breaks_switch)
                    || catches
                        .iter()
                        .any(|c| c.block.stmts.iter().any(stmt_breaks_switch))
                    || finally_block
                        .as_ref()
                        .is_some_and(|(_, b)| b.stmts.iter().any(stmt_breaks_switch))
            }
            TryStmt::TryWithResources {
                block,
                catches,
                finally_block,
                ..
            } => {
                block.stmts.iter().any(stmt_breaks_switch)
                    || catches
                        .iter()
                        .any(|c| c.block.stmts.iter().any(stmt_breaks_switch))
                    || finally_block
                        .as_ref()
                        .is_some_and(|(_, b)| b.stmts.iter().any(stmt_breaks_switch))
            }
        },
        // Breaks inside nested loops/switches do not exit this switch.
        Stmt::While(_)
        | Stmt::DoWhile(_)
        | Stmt::For(_)
        | Stmt::EnhancedFor(_)
        | Stmt::Switch(_) => false,
        _ => false,
    }
}

fn switch_always_terminates(switch_stmt: &java_lang::ast::SwitchStmt) -> bool {
    let has_default = switch_stmt.cases.iter().any(|group| {
        group.labels.iter().any(|label| {
            matches!(
                label,
                SwitchCase::Default { .. } | SwitchCase::CaseNullDefault { .. }
            )
        })
    });
    let has_break = switch_stmt
        .cases
        .iter()
        .any(|group| group.stmts.iter().any(stmt_breaks_switch));
    if !has_default || has_break || switch_stmt.cases.is_empty() {
        return false;
    }
    let mut next_completes = true;
    let mut any_completes = false;
    for group in switch_stmt.cases.iter().rev() {
        let arrow_group = group
            .colon_span
            .end()
            .saturating_sub(group.colon_span.start())
            >= 2;
        let last_completes = match group.stmts.last() {
            None => true,
            Some(last) => stmt_completes_normally(last),
        };
        let completes = if arrow_group {
            last_completes
        } else if last_completes {
            next_completes
        } else {
            false
        };
        if completes {
            any_completes = true;
        }
        next_completes = completes;
    }
    !any_completes
}

fn stmt_completes_normally(stmt: &Stmt) -> bool {
    match stmt {
        Stmt::Return(_) | Stmt::Throw(_) | Stmt::Break(_) | Stmt::Continue(_) => false,
        Stmt::Block(block) => block_completes_normally(block),
        Stmt::If(if_stmt) => match &if_stmt.else_clause {
            Some((_, else_stmt)) => {
                stmt_completes_normally(&if_stmt.then_stmt) || stmt_completes_normally(else_stmt)
            }
            None => true,
        },
        Stmt::While(while_stmt) => {
            let mut cond = &while_stmt.cond;
            while let Expr::Paren { expr, .. } = cond {
                cond = expr;
            }
            if matches!(cond, Expr::Literal(java_lang::ast::Lit::Bool(b)) if b.value)
                && !stmt_contains_loop_break(&while_stmt.body, 0)
            {
                false
            } else {
                true
            }
        }
        Stmt::For(for_stmt) => {
            let infinite = for_stmt.cond.as_ref().is_none_or(|cond| {
                let mut cond = cond;
                while let Expr::Paren { expr, .. } = cond {
                    cond = expr;
                }
                matches!(cond, Expr::Literal(java_lang::ast::Lit::Bool(b)) if b.value)
            });
            if infinite && !stmt_contains_loop_break(&for_stmt.body, 0) {
                false
            } else {
                true
            }
        }
        Stmt::Labeled(labeled) => stmt_completes_normally(&labeled.stmt),
        Stmt::DoWhile(do_while) => {
            let mut cond = &do_while.cond;
            while let Expr::Paren { expr, .. } = cond {
                cond = expr;
            }
            let forever = matches!(cond, Expr::Literal(java_lang::ast::Lit::Bool(b)) if b.value);
            !forever || stmt_contains_break(&do_while.body)
        }
        Stmt::Switch(switch_stmt) => !switch_always_terminates(switch_stmt),
        Stmt::Synchronized(sync) => block_completes_normally(&sync.body),
        Stmt::Try(TryStmt::Basic {
            block,
            catches,
            finally_block,
            ..
        })
        | Stmt::Try(TryStmt::TryWithResources {
            block,
            catches,
            finally_block,
            ..
        }) => {
            let mut normal = block_completes_normally(block)
                || catches
                    .iter()
                    .any(|catch| block_completes_normally(&catch.block));
            if let Some((_, finally)) = finally_block
                && !block_completes_normally(finally)
            {
                normal = false;
            }
            normal
        }
        _ => true,
    }
}

fn collect_stmt_labels(stmt: &Stmt, labels: &mut HashSet<String>) {
    match stmt {
        Stmt::Block(block) => {
            for stmt in &block.stmts {
                collect_stmt_labels(stmt, labels);
            }
        }
        Stmt::Labeled(labeled) => {
            labels.insert(labeled.label.name.clone());
            collect_stmt_labels(&labeled.stmt, labels);
        }
        Stmt::If(if_stmt) => {
            collect_stmt_labels(&if_stmt.then_stmt, labels);
            if let Some((_, else_stmt)) = &if_stmt.else_clause {
                collect_stmt_labels(else_stmt, labels);
            }
        }
        Stmt::Switch(switch) => {
            for group in &switch.cases {
                for stmt in &group.stmts {
                    collect_stmt_labels(stmt, labels);
                }
            }
        }
        Stmt::While(w) => collect_stmt_labels(&w.body, labels),
        Stmt::DoWhile(d) => collect_stmt_labels(&d.body, labels),
        Stmt::For(f) => collect_stmt_labels(&f.body, labels),
        Stmt::EnhancedFor(e) => collect_stmt_labels(&e.body, labels),
        Stmt::Synchronized(s) => {
            for stmt in &s.body.stmts {
                collect_stmt_labels(stmt, labels);
            }
        }
        Stmt::Try(t) => {
            let (block, catches, finally_block) = match t {
                TryStmt::Basic {
                    block,
                    catches,
                    finally_block,
                    ..
                }
                | TryStmt::TryWithResources {
                    block,
                    catches,
                    finally_block,
                    ..
                } => (block, catches, finally_block),
            };
            for stmt in &block.stmts {
                collect_stmt_labels(stmt, labels);
            }
            for catch in catches {
                for stmt in &catch.block.stmts {
                    collect_stmt_labels(stmt, labels);
                }
            }
            if let Some((_, block)) = finally_block {
                for stmt in &block.stmts {
                    collect_stmt_labels(stmt, labels);
                }
            }
        }
        _ => {}
    }
}

fn stmt_contains_loop_break(stmt: &Stmt, depth: u32) -> bool {
    let mut local_labels = HashSet::new();
    collect_stmt_labels(stmt, &mut local_labels);
    stmt_contains_loop_break_inner(stmt, depth, &local_labels)
}

fn stmt_contains_loop_break_inner(stmt: &Stmt, depth: u32, local_labels: &HashSet<String>) -> bool {
    match stmt {
        Stmt::Break(jump) => match &jump.label {
            Some(label) => !local_labels.contains(&label.name),
            None => depth == 0,
        },
        Stmt::Block(block) => block
            .stmts
            .iter()
            .any(|stmt| stmt_contains_loop_break_inner(stmt, depth, local_labels)),
        Stmt::If(if_stmt) => {
            stmt_contains_loop_break_inner(&if_stmt.then_stmt, depth, local_labels)
                || if_stmt
                    .else_clause
                    .as_ref()
                    .is_some_and(|(_, s)| stmt_contains_loop_break_inner(s, depth, local_labels))
        }
        Stmt::Labeled(labeled) => {
            stmt_contains_loop_break_inner(&labeled.stmt, depth, local_labels)
        }
        Stmt::Switch(switch) => switch.cases.iter().any(|group| {
            group
                .stmts
                .iter()
                .any(|stmt| stmt_contains_loop_break_inner(stmt, depth + 1, local_labels))
        }),
        Stmt::While(w) => stmt_contains_loop_break_inner(&w.body, depth + 1, local_labels),
        Stmt::DoWhile(d) => stmt_contains_loop_break_inner(&d.body, depth + 1, local_labels),
        Stmt::For(f) => stmt_contains_loop_break_inner(&f.body, depth + 1, local_labels),
        Stmt::EnhancedFor(e) => stmt_contains_loop_break_inner(&e.body, depth + 1, local_labels),
        Stmt::Synchronized(s) => s
            .body
            .stmts
            .iter()
            .any(|stmt| stmt_contains_loop_break_inner(stmt, depth, local_labels)),
        Stmt::Try(t) => {
            match t {
                TryStmt::Basic {
                    block,
                    catches,
                    finally_block,
                    ..
                } => {
                    block
                        .stmts
                        .iter()
                        .any(|stmt| stmt_contains_loop_break_inner(stmt, depth, local_labels))
                        || catches.iter().any(|c| {
                            c.block.stmts.iter().any(|stmt| {
                                stmt_contains_loop_break_inner(stmt, depth, local_labels)
                            })
                        })
                        || finally_block.as_ref().is_some_and(|(_, b)| {
                            b.stmts.iter().any(|stmt| {
                                stmt_contains_loop_break_inner(stmt, depth, local_labels)
                            })
                        })
                }
                TryStmt::TryWithResources {
                    block,
                    catches,
                    finally_block,
                    ..
                } => {
                    block
                        .stmts
                        .iter()
                        .any(|stmt| stmt_contains_loop_break_inner(stmt, depth, local_labels))
                        || catches.iter().any(|c| {
                            c.block.stmts.iter().any(|stmt| {
                                stmt_contains_loop_break_inner(stmt, depth, local_labels)
                            })
                        })
                        || finally_block.as_ref().is_some_and(|(_, b)| {
                            b.stmts.iter().any(|stmt| {
                                stmt_contains_loop_break_inner(stmt, depth, local_labels)
                            })
                        })
                }
            }
        }
        _ => false,
    }
}

fn stmt_contains_break(stmt: &Stmt) -> bool {
    match stmt {
        Stmt::Break(_) => true,
        Stmt::Block(block) => block.stmts.iter().any(stmt_contains_break),
        Stmt::If(if_stmt) => {
            stmt_contains_break(&if_stmt.then_stmt)
                || if_stmt
                    .else_clause
                    .as_ref()
                    .is_some_and(|(_, s)| stmt_contains_break(s))
        }
        Stmt::Labeled(labeled) => stmt_contains_break(&labeled.stmt),
        Stmt::While(w) => stmt_contains_break(&w.body),
        Stmt::DoWhile(d) => stmt_contains_break(&d.body),
        Stmt::For(f) => stmt_contains_break(&f.body),
        Stmt::EnhancedFor(e) => stmt_contains_break(&e.body),
        Stmt::Try(t) => match t {
            TryStmt::Basic {
                block,
                catches,
                finally_block,
                ..
            } => {
                block.stmts.iter().any(stmt_contains_break)
                    || catches
                        .iter()
                        .any(|c| c.block.stmts.iter().any(stmt_contains_break))
                    || finally_block
                        .as_ref()
                        .is_some_and(|(_, b)| b.stmts.iter().any(stmt_contains_break))
            }
            TryStmt::TryWithResources {
                block,
                catches,
                finally_block,
                ..
            } => {
                block.stmts.iter().any(stmt_contains_break)
                    || catches
                        .iter()
                        .any(|c| c.block.stmts.iter().any(stmt_contains_break))
                    || finally_block
                        .as_ref()
                        .is_some_and(|(_, b)| b.stmts.iter().any(stmt_contains_break))
            }
        },
        Stmt::Synchronized(s) => s.body.stmts.iter().any(stmt_contains_break),
        Stmt::Switch(s) => s
            .cases
            .iter()
            .any(|g| g.stmts.iter().any(stmt_contains_break)),
        _ => false,
    }
}

fn type_ast_mentions_var(ty_ast: &Type, vars: &HashSet<String>) -> Option<String> {
    match ty_ast {
        Type::Primitive(_) | Type::Void(_) => None,
        Type::Reference(reference) => match reference {
            ReferenceType::TypeVar(ident) => vars.contains(&ident.name).then(|| ident.name.clone()),
            ReferenceType::ClassOrInterfaceType(class) => {
                for segment in &class.path.segments {
                    if vars.contains(&segment.ident.name) {
                        return Some(segment.ident.name.clone());
                    }
                    if let Some(args) = &segment.args {
                        for arg in &args.args {
                            let found = match arg {
                                TypeArgument::Type(inner) => type_ast_mentions_var(inner, vars),
                                TypeArgument::Wildcard(wildcard) => wildcard
                                    .bound
                                    .as_ref()
                                    .map(|bound| match bound {
                                        WildcardBound::Extends(inner)
                                        | WildcardBound::Super(inner) => {
                                            type_ast_mentions_var(inner, vars)
                                        }
                                    })
                                    .unwrap_or(None),
                            };
                            if found.is_some() {
                                return found;
                            }
                        }
                    }
                }
                None
            }
            ReferenceType::Array(array) => type_ast_mentions_var(&array.elem_type, vars),
        },
    }
}

fn collect_constructor_local_names(stmts: &[Stmt], out: &mut HashSet<String>) {
    for stmt in stmts {
        match stmt {
            Stmt::LocalVarDecl(decl) => {
                for declarator in &decl.declarators {
                    if let Some(name) = &declarator.name {
                        out.insert(name.name.clone());
                    }
                    if let Some(init) = &declarator.initializer {
                        collect_expr_local_names(init, out);
                    }
                }
            }
            Stmt::Block(block) => collect_constructor_local_names(&block.stmts, out),
            Stmt::If(if_stmt) => {
                collect_constructor_local_names(
                    std::slice::from_ref(if_stmt.then_stmt.as_ref()),
                    out,
                );
                if let Some((_, else_stmt)) = &if_stmt.else_clause {
                    collect_constructor_local_names(std::slice::from_ref(else_stmt.as_ref()), out);
                }
            }
            Stmt::While(w) => {
                collect_constructor_local_names(std::slice::from_ref(w.body.as_ref()), out)
            }
            Stmt::DoWhile(d) => {
                collect_constructor_local_names(std::slice::from_ref(d.body.as_ref()), out)
            }
            Stmt::For(f) => {
                match &f.init {
                    java_lang::ast::ForInit::LocalVarDecl(decl) => {
                        collect_constructor_local_names(&[Stmt::LocalVarDecl(decl.clone())], out);
                    }
                    java_lang::ast::ForInit::Exprs(exprs) => {
                        for e in exprs {
                            collect_expr_local_names(e, out);
                        }
                    }
                }
                collect_constructor_local_names(std::slice::from_ref(f.body.as_ref()), out);
            }
            Stmt::EnhancedFor(e) => {
                for declarator in &e.var_decl.declarators {
                    if let Some(name) = &declarator.name {
                        out.insert(name.name.clone());
                    }
                }
                collect_constructor_local_names(std::slice::from_ref(e.body.as_ref()), out);
            }
            Stmt::Try(TryStmt::Basic {
                block,
                catches,
                finally_block,
                ..
            }) => {
                collect_constructor_local_names(&block.stmts, out);
                for catch in catches {
                    collect_constructor_local_names(&catch.block.stmts, out);
                }
                if let Some((_, fin)) = finally_block {
                    collect_constructor_local_names(&fin.stmts, out);
                }
            }
            Stmt::Try(TryStmt::TryWithResources {
                resources,
                block,
                catches,
                finally_block,
                ..
            }) => {
                for res in resources {
                    if let TryResource::Decl(decl) = res {
                        for d in &decl.declarators {
                            if let Some(name) = &d.name {
                                out.insert(name.name.clone());
                            }
                        }
                    }
                }
                collect_constructor_local_names(&block.stmts, out);
                for catch in catches {
                    collect_constructor_local_names(&catch.block.stmts, out);
                }
                if let Some((_, fin)) = finally_block {
                    collect_constructor_local_names(&fin.stmts, out);
                }
            }
            Stmt::Synchronized(sync) => collect_constructor_local_names(&sync.body.stmts, out),
            Stmt::Switch(sw) => {
                for group in &sw.cases {
                    collect_constructor_local_names(&group.stmts, out);
                }
            }
            Stmt::Labeled(l) => {
                collect_constructor_local_names(std::slice::from_ref(l.stmt.as_ref()), out)
            }
            _ => {}
        }
    }
}

fn collect_expr_local_names(expr: &Expr, out: &mut HashSet<String>) {
    match expr {
        Expr::Lambda(lambda) => {
            match &lambda.params {
                java_lang::ast::LambdaParams::List { params, .. } => {
                    for p in params {
                        if let java_lang::ast::LambdaParamName::Named(n) = &p.name {
                            out.insert(n.name.clone());
                        }
                    }
                }
                java_lang::ast::LambdaParams::IdentList { idents, .. } => {
                    for p in idents {
                        if let java_lang::ast::LambdaParamName::Named(n) = p {
                            out.insert(n.name.clone());
                        }
                    }
                }
                java_lang::ast::LambdaParams::Single(n) => {
                    if let java_lang::ast::LambdaParamName::Named(n) = n {
                        out.insert(n.name.clone());
                    }
                }
            }
            if let java_lang::ast::LambdaBody::Block(block) = &lambda.body {
                collect_constructor_local_names(&block.stmts, out);
            }
        }
        _ => {}
    }
}

fn constructor_field_assignments(
    constructor: &ConstructorDecl,
    fields: &HashSet<String>,
    params: &HashSet<String>,
) -> Vec<(String, Span, Vec<u8>)> {
    fn next_branch(counter: &mut u8) -> u8 {
        let id = *counter;
        *counter = counter.wrapping_add(1);
        id
    }
    fn scan_expr(
        expr: &Expr,
        fields: &HashSet<String>,
        params: &HashSet<String>,
        path: &mut Vec<u8>,
        out: &mut Vec<(String, Span, Vec<u8>)>,
    ) {
        match expr {
            Expr::Assign(assign) => {
                match &assign.target {
                    AssignTarget::Ident(ident) => {
                        if fields.contains(&ident.name) && !params.contains(&ident.name) {
                            out.push((ident.name.clone(), ident.span(), path.clone()));
                        }
                    }
                    AssignTarget::FieldAccess(access) => {
                        if let Expr::This(_) | Expr::Super(_) = access.target.as_ref()
                            && fields.contains(&access.field.name)
                        {
                            out.push((
                                access.field.name.clone(),
                                access.field.span(),
                                path.clone(),
                            ));
                        }
                    }
                    AssignTarget::ArrayAccess(_) => {}
                }
                scan_expr(&assign.value, fields, params, path, out);
            }
            Expr::Paren { expr, .. } => scan_expr(expr, fields, params, path, out),
            Expr::Unary(unary) => {
                if matches!(
                    unary.op,
                    java_lang::ast::UnaryOp::PreInc
                        | java_lang::ast::UnaryOp::PostInc
                        | java_lang::ast::UnaryOp::PreDec
                        | java_lang::ast::UnaryOp::PostDec
                ) && let Expr::Ident(ident) = unary.expr.as_ref()
                    && fields.contains(&ident.name)
                    && !params.contains(&ident.name)
                {
                    out.push((ident.name.clone(), ident.span(), path.clone()));
                }
                scan_expr(&unary.expr, fields, params, path, out);
            }
            Expr::Binary(binary) => {
                scan_expr(&binary.left, fields, params, path, out);
                scan_expr(&binary.right, fields, params, path, out);
            }
            Expr::Conditional(c) => {
                scan_expr(&c.cond, fields, params, path, out);
                scan_expr(&c.then_expr, fields, params, path, out);
                scan_expr(&c.else_expr, fields, params, path, out);
            }
            Expr::MethodCall(call) => {
                if let Some(receiver) = &call.receiver {
                    scan_expr(receiver, fields, params, path, out);
                }
                for arg in &call.args {
                    scan_expr(arg, fields, params, path, out);
                }
            }
            Expr::NewClass(new_class) => {
                for arg in &new_class.args {
                    scan_expr(arg, fields, params, path, out);
                }
            }
            Expr::ArrayAccess(access) => {
                scan_expr(&access.array, fields, params, path, out);
                scan_expr(&access.index, fields, params, path, out);
            }
            Expr::FieldAccess(access) => scan_expr(&access.target, fields, params, path, out),
            Expr::Cast(cast) => scan_expr(&cast.expr, fields, params, path, out),
            Expr::ArrayInit(init) => {
                for element in &init.elements {
                    scan_expr(element, fields, params, path, out);
                }
            }
            _ => {}
        }
    }
    fn scan_stmt(
        stmt: &Stmt,
        fields: &HashSet<String>,
        params: &HashSet<String>,
        path: &mut Vec<u8>,
        out: &mut Vec<(String, Span, Vec<u8>)>,
        counter: &mut u8,
    ) {
        match stmt {
            Stmt::Block(block) => {
                for inner in &block.stmts {
                    scan_stmt(inner, fields, params, path, out, counter);
                }
            }
            Stmt::Expr(expr_stmt) => scan_expr(&expr_stmt.expr, fields, params, path, out),
            Stmt::LocalVarDecl(decl) => {
                for declarator in &decl.declarators {
                    if let Some(init) = &declarator.initializer {
                        scan_expr(init, fields, params, path, out);
                    }
                }
            }
            Stmt::If(if_stmt) => {
                scan_expr(&if_stmt.cond, fields, params, path, out);
                path.push(next_branch(counter));
                scan_stmt(&if_stmt.then_stmt, fields, params, path, out, counter);
                path.pop();
                if let Some((_, else_stmt)) = &if_stmt.else_clause {
                    path.push(next_branch(counter));
                    scan_stmt(else_stmt, fields, params, path, out, counter);
                    path.pop();
                }
            }
            Stmt::Return(return_stmt) => {
                if let Some(value) = &return_stmt.value {
                    scan_expr(value, fields, params, path, out);
                }
            }
            Stmt::Throw(throw_stmt) => scan_expr(&throw_stmt.expr, fields, params, path, out),
            Stmt::While(while_stmt) => {
                scan_expr(&while_stmt.cond, fields, params, path, out);
                scan_stmt(&while_stmt.body, fields, params, path, out, counter);
            }
            Stmt::For(for_stmt) => {
                for update in &for_stmt.update {
                    scan_expr(update, fields, params, path, out);
                }
                scan_stmt(&for_stmt.body, fields, params, path, out, counter);
            }
            Stmt::Try(TryStmt::Basic {
                block,
                catches,
                finally_block,
                ..
            }) => {
                scan_stmt(
                    &Stmt::Block(block.clone()),
                    fields,
                    params,
                    path,
                    out,
                    counter,
                );
                for catch in catches {
                    path.push(next_branch(counter));
                    scan_stmt(
                        &Stmt::Block(catch.block.clone()),
                        fields,
                        params,
                        path,
                        out,
                        counter,
                    );
                    path.pop();
                }
                if let Some((_, finally)) = finally_block {
                    scan_stmt(
                        &Stmt::Block(finally.clone()),
                        fields,
                        params,
                        path,
                        out,
                        counter,
                    );
                }
            }
            Stmt::Try(TryStmt::TryWithResources {
                block,
                catches,
                finally_block,
                ..
            }) => {
                scan_stmt(
                    &Stmt::Block(block.clone()),
                    fields,
                    params,
                    path,
                    out,
                    counter,
                );
                for catch in catches {
                    path.push(next_branch(counter));
                    scan_stmt(
                        &Stmt::Block(catch.block.clone()),
                        fields,
                        params,
                        path,
                        out,
                        counter,
                    );
                    path.pop();
                }
                if let Some((_, finally)) = finally_block {
                    scan_stmt(
                        &Stmt::Block(finally.clone()),
                        fields,
                        params,
                        path,
                        out,
                        counter,
                    );
                }
            }
            Stmt::Synchronized(sync) => scan_stmt(
                &Stmt::Block(sync.body.clone()),
                fields,
                params,
                path,
                out,
                counter,
            ),
            Stmt::Switch(switch) => {
                for group in &switch.cases {
                    path.push(next_branch(counter));
                    for inner in &group.stmts {
                        scan_stmt(inner, fields, params, path, out, counter);
                    }
                    path.pop();
                }
            }
            Stmt::Labeled(labeled) => scan_stmt(&labeled.stmt, fields, params, path, out, counter),
            _ => {}
        }
    }
    let mut out = Vec::new();
    let mut path = Vec::new();
    let mut shadowed = params.clone();
    let mut counter = 0u8;
    collect_constructor_local_names(&constructor.body.stmts, &mut shadowed);
    for stmt in &constructor.body.stmts {
        scan_stmt(stmt, fields, &shadowed, &mut path, &mut out, &mut counter);
    }
    out
}

#[derive(Clone, Default)]
struct FlowCtx {
    loop_depth: u32,
    switch_depth: u32,
    labels: Vec<(String, bool)>,
}

fn annotation_expr_type(expr: &Expr) -> Option<TypeId> {
    match expr {
        Expr::Paren { expr, .. } => annotation_expr_type(expr),
        Expr::Literal(lit) => Some(match lit {
            java_lang::ast::Lit::Str(_) => ty::string_type(),
            java_lang::ast::Lit::Bool(_) => ty::prim(Prim::Boolean),
            java_lang::ast::Lit::Char(_) => ty::prim(Prim::Char),
            java_lang::ast::Lit::Int(int) => {
                if int.value.ends_with(['l', 'L']) {
                    ty::prim(Prim::Long)
                } else {
                    ty::prim(Prim::Int)
                }
            }
            java_lang::ast::Lit::Float(float) => {
                if float.value.ends_with(['f', 'F']) {
                    ty::prim(Prim::Float)
                } else {
                    ty::prim(Prim::Double)
                }
            }
            java_lang::ast::Lit::Null(_) => ty::null_type(),
        }),
        Expr::Unary(unary) => annotation_expr_type(&unary.expr),
        Expr::Binary(binary) => {
            let left = annotation_expr_type(&binary.left)?;
            let right = annotation_expr_type(&binary.right)?;
            if ty::class_name(left).is_some_and(|name| name.as_ref() == "java.lang.String")
                || ty::class_name(right).is_some_and(|name| name.as_ref() == "java.lang.String")
            {
                Some(ty::string_type())
            } else {
                Some(left)
            }
        }
        Expr::ClassLit { .. } => Some(ty::class("java.lang.Class", Vec::new())),
        _ => None,
    }
}

trait ConstructorBodyBlock {
    fn as_block(&self) -> Block;
}

impl ConstructorBodyBlock for java_lang::ast::ConstructorBody {
    fn as_block(&self) -> Block {
        Block {
            leading_comments: Vec::new(),
            brace_span: self.brace_span,
            stmts: self.stmts.clone(),
        }
    }
}

fn type_has_uncertain_component(ty_id: TypeId) -> bool {
    match ty::get(ty_id) {
        ty::Ty::Var(var) => {
            ty::is_inference_var(var)
                || ty::var_capture_origin(var).is_some()
                || ty::var_data(var).from_enclosing
        }
        ty::Ty::Wildcard { .. } | ty::Ty::Unknown => true,
        ty::Ty::Class(class_ty) => class_ty
            .args
            .iter()
            .any(|&arg| type_has_uncertain_component(arg)),
        ty::Ty::Array(element) => type_has_uncertain_component(element),
        ty::Ty::Intersection(parts) => parts.iter().any(|&part| type_has_uncertain_component(part)),
        _ => false,
    }
}

fn type_has_open_component(ty_id: TypeId, depth: usize) -> bool {
    if depth > 24 {
        return true;
    }
    match ty::get(ty_id) {
        ty::Ty::Unknown | ty::Ty::Var(_) | ty::Ty::Wildcard { .. } => true,
        ty::Ty::Class(class_ty) => class_ty
            .args
            .iter()
            .any(|&arg| type_has_open_component(arg, depth + 1)),
        ty::Ty::Array(element) => type_has_open_component(element, depth + 1),
        ty::Ty::Intersection(parts) => parts
            .iter()
            .any(|&part| type_has_open_component(part, depth + 1)),
        _ => false,
    }
}

fn type_contains_any_var(ty_id: TypeId) -> bool {
    match ty::get(ty_id) {
        ty::Ty::Var(_) => true,
        ty::Ty::Class(class_ty) => class_ty.args.iter().any(|&a| type_contains_any_var(a)),
        ty::Ty::Array(element) => type_contains_any_var(element),
        ty::Ty::Wildcard {
            bound: Some(bound), ..
        } => type_contains_any_var(bound),
        ty::Ty::Intersection(parts) => parts.iter().any(|&p| type_contains_any_var(p)),
        _ => false,
    }
}

fn collect_block_assigned_names(stmts: &[Stmt], out: &mut HashSet<String>) {
    for stmt in stmts {
        match stmt {
            Stmt::Expr(expr) => collect_assigned_expr(&expr.expr, out),
            Stmt::LocalVarDecl(decl) => {
                for declarator in &decl.declarators {
                    if let Some(init) = &declarator.initializer {
                        collect_assigned_expr(init, out);
                    }
                }
            }
            Stmt::Block(block) => collect_block_assigned_names(&block.stmts, out),
            Stmt::If(if_stmt) => {
                collect_block_assigned_names(std::slice::from_ref(if_stmt.then_stmt.as_ref()), out);
                if let Some((_, else_stmt)) = &if_stmt.else_clause {
                    collect_block_assigned_names(std::slice::from_ref(else_stmt.as_ref()), out);
                }
            }
            Stmt::Try(TryStmt::Basic {
                block,
                catches,
                finally_block,
                ..
            }) => {
                collect_block_assigned_names(&block.stmts, out);
                for catch in catches {
                    collect_block_assigned_names(&catch.block.stmts, out);
                }
                if let Some((_, fin)) = finally_block {
                    collect_block_assigned_names(&fin.stmts, out);
                }
            }
            Stmt::Try(TryStmt::TryWithResources {
                block,
                catches,
                finally_block,
                ..
            }) => {
                collect_block_assigned_names(&block.stmts, out);
                for catch in catches {
                    collect_block_assigned_names(&catch.block.stmts, out);
                }
                if let Some((_, fin)) = finally_block {
                    collect_block_assigned_names(&fin.stmts, out);
                }
            }
            Stmt::Synchronized(sync) => collect_block_assigned_names(&sync.body.stmts, out),
            _ => {}
        }
    }
}

fn collect_assigned_expr(expr: &Expr, out: &mut HashSet<String>) {
    match expr {
        Expr::Assign(assign) => match &assign.target {
            AssignTarget::Ident(ident) => {
                out.insert(ident.name.clone());
            }
            AssignTarget::FieldAccess(access) => {
                out.insert(access.field.name.clone());
            }
            AssignTarget::ArrayAccess(access) => {
                collect_assigned_expr(&access.array, out);
                collect_assigned_expr(&access.index, out);
            }
        },
        Expr::Paren { expr, .. } => collect_assigned_expr(expr, out),
        Expr::Binary(binary) => {
            collect_assigned_expr(&binary.left, out);
            collect_assigned_expr(&binary.right, out);
        }
        Expr::Unary(unary) => collect_assigned_expr(&unary.expr, out),
        Expr::Conditional(c) => {
            collect_assigned_expr(&c.then_expr, out);
            collect_assigned_expr(&c.else_expr, out);
        }
        Expr::MethodCall(call) => {
            for arg in &call.args {
                collect_assigned_expr(arg, out);
            }
        }
        _ => {}
    }
}

fn type_ast_is_var(ty_ast: &Type) -> bool {
    match ty_ast {
        Type::Reference(ReferenceType::ClassOrInterfaceType(class)) => {
            class.path.segments.len() == 1
                && class.path.segments[0].args.is_none()
                && class.path.segments[0].ident.name == "var"
        }
        _ => false,
    }
}

fn type_has_unresolved_class(engine: &mut Engine<'_>, ty_id: TypeId) -> bool {
    match ty::get(ty_id) {
        ty::Ty::Class(class_ty) => {
            if engine.universe.class_info(&class_ty.name).is_none() {
                return true;
            }
            class_ty
                .args
                .iter()
                .any(|&arg| type_has_unresolved_class(engine, arg))
        }
        ty::Ty::Array(element) => type_has_unresolved_class(engine, element),
        ty::Ty::Wildcard {
            bound: Some(bound), ..
        } => type_has_unresolved_class(engine, bound),
        ty::Ty::Intersection(parts) => parts
            .iter()
            .any(|&part| type_has_unresolved_class(engine, part)),
        _ => false,
    }
}

fn block_contains_switch_stmt(block: &Block) -> bool {
    block.stmts.iter().any(stmt_has_switch_stmt)
}

fn stmt_has_switch_stmt(stmt: &Stmt) -> bool {
    match stmt {
        Stmt::Switch(_) => true,
        Stmt::Block(block) => block_contains_switch_stmt(block),
        Stmt::If(if_stmt) => {
            stmt_has_switch_stmt(&if_stmt.then_stmt)
                || if_stmt
                    .else_clause
                    .as_ref()
                    .is_some_and(|(_, s)| stmt_has_switch_stmt(s))
        }
        Stmt::While(w) => stmt_has_switch_stmt(&w.body),
        Stmt::DoWhile(d) => stmt_has_switch_stmt(&d.body),
        Stmt::For(f) => stmt_has_switch_stmt(&f.body),
        Stmt::EnhancedFor(e) => stmt_has_switch_stmt(&e.body),
        Stmt::Synchronized(s) => block_contains_switch_stmt(&s.body),
        Stmt::Labeled(l) => stmt_has_switch_stmt(&l.stmt),
        Stmt::Try(t) => match t {
            TryStmt::Basic {
                block,
                catches,
                finally_block,
                ..
            } => {
                block_contains_switch_stmt(block)
                    || catches.iter().any(|c| block_contains_switch_stmt(&c.block))
                    || finally_block
                        .as_ref()
                        .is_some_and(|(_, b)| block_contains_switch_stmt(b))
            }
            TryStmt::TryWithResources {
                block,
                catches,
                finally_block,
                ..
            } => {
                block_contains_switch_stmt(block)
                    || catches.iter().any(|c| block_contains_switch_stmt(&c.block))
                    || finally_block
                        .as_ref()
                        .is_some_and(|(_, b)| block_contains_switch_stmt(b))
            }
        },
        _ => false,
    }
}

pub(super) struct ElementModifiers;
impl ElementModifiers {
    pub(super) fn has_static(mods: &[Modifier]) -> bool {
        has_static(mods)
    }
}

impl Engine<'_> {
    fn report_expr(&mut self, expr: &Expr, code: &'static str, message: String) {
        self.report_span(expr.span(), code, message);
    }

    fn type_text(ty_id: TypeId) -> String {
        if ty::is_null(ty_id) {
            "<nulltype>".to_owned()
        } else if ty::is_void(ty_id) {
            "void".to_owned()
        } else {
            ty::render_type(ty_id)
        }
    }

    pub(super) fn fits_integral_target(value: i64, to: Prim) -> bool {
        match to {
            Prim::Byte => (-128..=127).contains(&value),
            Prim::Short => (-32768..=32767).contains(&value),
            Prim::Char => (0..=65535).contains(&value),
            Prim::Int => i32::try_from(value).is_ok(),
            _ => true,
        }
    }

    fn expr_may_be_constant_expression(&mut self, expr: &Expr) -> bool {
        match expr {
            Expr::Literal(_) => true,
            Expr::Paren { expr, .. } => self.expr_may_be_constant_expression(expr),
            Expr::Cast(cast) => self.expr_may_be_constant_expression(&cast.expr),
            Expr::Unary(unary) => self.expr_may_be_constant_expression(&unary.expr),
            Expr::Binary(binary) => {
                matches!(
                    binary.op.op,
                    java_lang::ast::BinOp::Add
                        | java_lang::ast::BinOp::Sub
                        | java_lang::ast::BinOp::Mul
                        | java_lang::ast::BinOp::Div
                        | java_lang::ast::BinOp::Rem
                        | java_lang::ast::BinOp::LShift
                        | java_lang::ast::BinOp::RShift
                        | java_lang::ast::BinOp::URShift
                        | java_lang::ast::BinOp::And
                        | java_lang::ast::BinOp::Or
                        | java_lang::ast::BinOp::Xor
                ) && self.expr_may_be_constant_expression(&binary.left)
                    && self.expr_may_be_constant_expression(&binary.right)
            }
            Expr::Ident(ident) => self
                .lookup_local(&ident.name)
                .is_none_or(|binding| binding.is_final),
            Expr::FieldAccess(_) => true,
            Expr::ClassLit { .. } => true,
            _ => false,
        }
    }

    fn expr_is_non_constant_case_label(&mut self, expr: &Expr) -> bool {
        match expr {
            Expr::Paren { expr, .. } => self.expr_is_non_constant_case_label(expr),
            Expr::Unary(unary) => self.expr_is_non_constant_case_label(&unary.expr),
            Expr::Binary(binary) => {
                self.expr_is_non_constant_case_label(&binary.left)
                    || self.expr_is_non_constant_case_label(&binary.right)
            }
            Expr::Ident(ident) => self
                .lookup_local(&ident.name)
                .is_some_and(|binding| !binding.is_final),
            Expr::MethodCall(_) | Expr::NewClass(_) => true,
            _ => false,
        }
    }

    pub(super) fn const_int_value(expr: &Expr) -> Option<i64> {
        match expr {
            Expr::Paren { expr, .. } => Self::const_int_value(expr),
            Expr::Unary(unary) => match unary.op {
                java_lang::ast::UnaryOp::Neg => {
                    Self::const_int_value(&unary.expr).and_then(|v| v.checked_neg())
                }
                java_lang::ast::UnaryOp::PreInc
                | java_lang::ast::UnaryOp::PostInc
                | java_lang::ast::UnaryOp::PreDec
                | java_lang::ast::UnaryOp::PostDec => None,
                _ => None,
            },
            Expr::Literal(java_lang::ast::Lit::Int(int)) => parse_int_literal(&int.value),
            Expr::Literal(java_lang::ast::Lit::Char(ch)) => parse_char_literal(&ch.value),
            _ => None,
        }
    }

    pub(super) fn is_assignable_value(
        &mut self,
        expr: Option<&Expr>,
        from: TypeId,
        to: TypeId,
    ) -> bool {
        if from == to || ty::is_unknown(from) || ty::is_unknown(to) {
            return true;
        }
        if matches!(ty::get(from), ty::Ty::Wildcard { .. }) {
            return true;
        }
        if !self.type_is_certain(from) || !self.type_is_certain(to) {
            self.cert_assign_skip += 1;
            return true;
        }
        if ty::same_structure(from, to, 0) {
            return true;
        }
        if ty::is_void(from) || ty::is_void(to) {
            return false;
        }
        if let (ty::Ty::Class(from_class), ty::Ty::Class(to_class)) = (ty::get(from), ty::get(to))
            && from_class.name.ends_with("$anon")
            && let Some(info) = self.universe.class_info(&from_class.name)
            && let Some(superclass) = info.superclass
            && let (Some(super_class), _) = (ty::class_of(superclass), ())
            && super_class.name == to_class.name
        {
            return self.is_assignable_value(None, superclass, to);
        }
        if ty::is_null(from) {
            return !ty::is_primitive(to);
        }
        if ty::is_null(to) {
            return ty::is_null(from);
        }
        if let ty::Ty::Var(var) = ty::get(to)
            && !ty::is_inference_var(var)
            && ty::var_capture_origin(var).is_some()
        {
            let lower = ty::var_lower(var);
            if lower.is_empty() {
                return false;
            }
            return lower
                .iter()
                .any(|&bound| self.is_assignable_value(None, from, bound));
        }
        match ty::get(to) {
            ty::Ty::Wildcard { kind, bound } => {
                return match (kind, bound) {
                    (ty::WildKind::Unbounded, _) => false,
                    (ty::WildKind::Extends, _) => false,
                    (ty::WildKind::Super, Some(bound)) => self.universe.is_subtype(from, bound),
                    (ty::WildKind::Super, None) => false,
                };
            }
            ty::Ty::Prim(prim) => {
                if let Some(from_prim) = ty::prim_of(from) {
                    if from_prim.widens_to(prim) {
                        return true;
                    }
                    if matches!(from_prim, Prim::Byte | Prim::Short | Prim::Char | Prim::Int)
                        && matches!(prim, Prim::Byte | Prim::Short | Prim::Char)
                    {
                        if let Some(value) = expr.and_then(Self::const_int_value) {
                            return Self::fits_integral_target(value, prim);
                        }
                        return expr.is_some_and(|expr| self.expr_may_be_constant_expression(expr));
                    }
                    return false;
                }
            }
            _ => {}
        }
        self.universe.is_assignable(from, to, true)
    }

    pub(super) fn conversion_message(&self, from: TypeId, to: TypeId) -> String {
        let from_text = Self::type_text(from);
        let to_text = Self::type_text(to);
        if ty::is_null(from) {
            return format!("incompatible types: <nulltype> cannot be converted to {to_text}");
        }
        if ty::is_void(from) {
            return format!("incompatible types: void cannot be converted to {to_text}");
        }
        if let (Some(a), Some(b)) = (ty::prim_of(from), ty::prim_of(to)) {
            if a.is_numeric() && b.is_numeric() {
                return format!(
                    "incompatible types: possible lossy conversion from {} to {}",
                    a.name(),
                    b.name()
                );
            }
        }
        format!("incompatible types: {from_text} cannot be converted to {to_text}")
    }

    fn report_incompatible(
        &mut self,
        expr: &Expr,
        from: TypeId,
        to: TypeId,
        context: crate::diagnostics::ConversionContext,
    ) {
        let message = self.conversion_message(from, to);
        self.report_conversion_expr(expr, message, from, to, context);
    }

    pub(super) fn report_conversion_span(
        &mut self,
        span: Span,
        from: TypeId,
        to: TypeId,
        context: crate::diagnostics::ConversionContext,
    ) {
        let message = self.conversion_message(from, to);
        self.report_with_meta(
            span,
            "incompatible-types",
            message,
            1,
            Some(from),
            Some(to),
            false,
            false,
            context,
        );
    }

    pub(super) fn report_lambda_conversion(
        &mut self,
        span: Span,
        message: String,
        from: TypeId,
        to: TypeId,
    ) {
        let castable = self.is_castable(from, to);
        self.report_with_meta(
            span,
            "lambda-return",
            message,
            1,
            Some(from),
            Some(to),
            castable,
            false,
            crate::diagnostics::ConversionContext::Other,
        );
    }

    pub(super) fn check_initializer(&mut self, expr: &Expr, actual: TypeId, expected: TypeId) {
        self.check_initializer_with_name(expr, actual, expected, None);
    }

    pub(super) fn check_initializer_with_name(
        &mut self,
        expr: &Expr,
        actual: TypeId,
        expected: TypeId,
        name: Option<&str>,
    ) {
        let _ = name;
        if ty::is_unknown(actual) || ty::is_unknown(expected) {
            return;
        }
        if self.is_raw_unchecked_conversion(actual, expected)
            && self.type_is_certain(actual)
            && self.type_is_certain(expected)
        {
            self.report_span_warning(expr.span(), "unchecked", "unchecked conversion".to_owned());
        }
        if matches!(expr, Expr::ArrayInit(_)) && ty::array_element(expected).is_none() {
            self.report_expr(
                expr,
                "array-initializer",
                "array initializer not allowed here".to_owned(),
            );
            return;
        }
        if ty::is_void(actual) {
            let message = self.conversion_message(actual, expected);
            self.report_conversion_expr(
                expr,
                message,
                actual,
                expected,
                crate::diagnostics::ConversionContext::Initializer,
            );
            return;
        }
        if !self.is_uncertain_method_result(expr, actual, expected)
            && !self.is_assignable_value(Some(expr), actual, expected)
        {
            self.report_incompatible(
                expr,
                actual,
                expected,
                crate::diagnostics::ConversionContext::Initializer,
            );
        }
    }

    pub(super) fn check_var_initializer(
        &mut self,
        _decl: &LocalVarDeclStmt,
        expr: &Expr,
        actual: TypeId,
    ) {
        if ty::is_null(actual) {
            self.report_expr(
                expr,
                "var-inference",
                "cannot infer type for local variable declared with 'var'".to_owned(),
            );
        } else if matches!(expr, Expr::ArrayInit(_)) {
            self.report_expr(
                expr,
                "var-inference",
                "cannot infer type for local variable declared with 'var' from array initializer"
                    .to_owned(),
            );
        } else if matches!(expr, Expr::Lambda(_) | Expr::MethodRef(_)) {
            self.report_expr(
                expr,
                "var-inference",
                "cannot infer type for local variable declared with 'var' from lambda or method reference"
                    .to_owned(),
            );
        }
    }

    pub(super) fn check_return(
        &mut self,
        span: Span,
        value: Option<(&Expr, TypeId)>,
        expected: TypeId,
        in_lambda: bool,
    ) {
        if ty::is_unknown(expected) {
            return;
        }
        if ty::is_void(expected) {
            if let Some((expr, _)) = value {
                let _ = span;
                if in_lambda && let Some(last) = self.lambda_block_failures.last_mut() {
                    *last = true;
                }
                self.report_expr(
                    expr,
                    "unexpected-return-value",
                    "incompatible types: unexpected return value".to_owned(),
                );
            }
            return;
        }
        match value {
            None => {
                if in_lambda && let Some(last) = self.lambda_block_failures.last_mut() {
                    *last = true;
                }
                self.report_span(
                    span,
                    "missing-return-value",
                    "missing return value".to_owned(),
                );
            }
            Some((expr, actual)) => {
                if ty::is_unknown(actual) {
                    return;
                }
                if in_lambda && (!ty::is_proper_type(actual) || !ty::is_proper_type(expected)) {
                    return;
                }
                if self.is_raw_unchecked_conversion(actual, expected)
                    && self.type_is_certain(actual)
                    && self.type_is_certain(expected)
                {
                    self.report_span_warning(
                        expr.span(),
                        "unchecked",
                        "unchecked conversion".to_owned(),
                    );
                }
                if !self.is_uncertain_method_result(expr, actual, expected)
                    && !self.is_assignable_value(Some(expr), actual, expected)
                {
                    if in_lambda && let Some(last) = self.lambda_block_failures.last_mut() {
                        *last = true;
                    }
                    if in_lambda {
                        self.report_lambda_conversion(
                            expr.span(),
                            format!(
                                "incompatible types: bad return type in lambda expression: {} cannot be converted to {}",
                                Self::type_text(actual),
                                Self::type_text(expected)
                            ),
                            actual,
                            expected,
                        );
                    } else {
                        self.report_incompatible(
                            expr,
                            actual,
                            expected,
                            crate::diagnostics::ConversionContext::Return,
                        );
                    }
                }
            }
        }
    }

    pub(super) fn check_class_literal(&mut self, ty_ast: &Type) {
        let is_type_var = matches!(ty_ast, Type::Reference(ReferenceType::TypeVar(_)))
            || match ty_ast {
                Type::Reference(ReferenceType::ClassOrInterfaceType(class)) => {
                    class.path.segments.len() == 1
                        && class.path.segments[0].args.is_none()
                        && self
                            .current_type_vars()
                            .contains_key(&class.path.segments[0].ident.name)
                }
                _ => false,
            };
        if is_type_var {
            self.report_span(
                ty_ast.span(),
                "class-literal",
                "cannot select from a type variable".to_owned(),
            );
        }
    }

    pub(super) fn check_throw(&mut self, expr: &Expr, actual: TypeId) {
        let throwable = ty::class("java.lang.Throwable", Vec::new());
        if ty::is_unknown(actual) || ty::is_null(actual) || ty::is_void(actual) {
            if ty::is_void(actual) {
                self.report_conversion_expr(
                    expr,
                    "incompatible types: void cannot be converted to Throwable".to_owned(),
                    actual,
                    throwable,
                    crate::diagnostics::ConversionContext::Other,
                );
            }
            return;
        }
        if ty::is_primitive(actual) || !self.universe.is_subtype(actual, throwable) {
            let text = Self::type_text(actual);
            self.report_conversion_expr(
                expr,
                format!("incompatible types: {text} cannot be converted to Throwable"),
                actual,
                throwable,
                crate::diagnostics::ConversionContext::Other,
            );
        }
    }

    pub(super) fn check_synchronized(&mut self, expr: &Expr, actual: TypeId) {
        if ty::is_unknown(actual) {
            return;
        }
        if ty::is_primitive(actual) || ty::is_void(actual) || ty::is_null(actual) {
            self.report_expr(
                expr,
                "unexpected-type",
                format!(
                    "unexpected type: {} cannot be converted to Object",
                    Self::type_text(actual)
                ),
            );
        }
    }

    pub(super) fn check_condition(&mut self, expr: &Expr, actual: TypeId) {
        if ty::is_unknown(actual) {
            return;
        }
        if actual == ty::prim(Prim::Boolean)
            || ty::class_name(actual).is_some_and(|name| name.as_ref() == "java.lang.Boolean")
        {
            return;
        }
        self.report_incompatible(
            expr,
            actual,
            ty::prim(Prim::Boolean),
            crate::diagnostics::ConversionContext::Other,
        );
    }

    pub(super) fn check_assert_detail(&mut self, _expr: &Expr, _actual: TypeId) {}

    pub(super) fn check_array_index(&mut self, expr: &Expr, index_ty: TypeId) {
        if ty::is_unknown(index_ty)
            || matches!(ty::get(index_ty), ty::Ty::Var(_) | ty::Ty::Wildcard { .. })
        {
            return;
        }
        let unboxed = self.unbox(index_ty);
        match ty::prim_of(unboxed) {
            Some(Prim::Byte | Prim::Short | Prim::Char | Prim::Int) => {}
            _ => {
                if ty::is_primitive(index_ty)
                    || ty::prim_of(unboxed).is_some()
                    || ty::is_null(index_ty)
                {
                    let message = self.conversion_message(index_ty, ty::prim(Prim::Int));
                    self.report_conversion_expr(
                        expr,
                        message,
                        index_ty,
                        ty::prim(Prim::Int),
                        crate::diagnostics::ConversionContext::Other,
                    );
                } else {
                    self.report_incompatible(
                        expr,
                        index_ty,
                        ty::prim(Prim::Int),
                        crate::diagnostics::ConversionContext::Other,
                    );
                }
            }
        }
    }

    pub(super) fn check_array_access(&mut self, array: &Expr, array_ty: TypeId) {
        if ty::is_unknown(array_ty) || ty::array_element(array_ty).is_some() {
            return;
        }
        if ty::is_null(array_ty) || ty::is_void(array_ty) || ty::is_primitive(array_ty) {
            self.report_expr(
                array,
                "array-required",
                format!("array required, but {} found", Self::type_text(array_ty)),
            );
        } else if let Some(class_ty) = ty::class_of(array_ty)
            && self.universe.class_info(&class_ty.name).is_some()
        {
            self.report_expr(
                array,
                "array-required",
                format!("array required, but {} found", Self::type_text(array_ty)),
            );
        }
    }

    pub(super) fn check_generic_array_creation(&mut self, ty_ast: &Type, base: TypeId) {
        let is_generic = match ty::get(base) {
            ty::Ty::Var(_) => true,
            ty::Ty::Class(class_ty) => {
                !class_ty.args.is_empty()
                    && !class_ty.args.iter().all(|&arg| {
                        matches!(
                            ty::get(arg),
                            ty::Ty::Wildcard {
                                kind: ty::WildKind::Unbounded,
                                ..
                            }
                        )
                    })
            }
            ty::Ty::Intersection(_) => true,
            _ => false,
        };
        if is_generic {
            self.report_span(
                ty_ast.span(),
                "generic-array-creation",
                "generic array creation".to_owned(),
            );
        }
    }

    fn is_castable(&mut self, from: TypeId, to: TypeId) -> bool {
        self.universe.is_castable(from, to)
    }

    pub(super) fn check_cast(
        &mut self,
        cast: &java_lang::ast::CastExpr,
        source: TypeId,
        target: TypeId,
    ) {
        if ty::is_unknown(source) || ty::is_unknown(target) {
            return;
        }
        if !self.is_castable(source, target) {
            let from_text = Self::type_text(source);
            let to_text = Self::type_text(target);
            self.report_span(
                cast.span(),
                "inconvertible-types",
                format!("incompatible types: {from_text} cannot be cast to {to_text}"),
            );
        }
    }

    pub(super) fn check_instanceof(
        &mut self,
        instanceof: &java_lang::ast::InstanceofExpr,
        source: TypeId,
    ) {
        let ctx = self.parse_ctx();
        let vars = self.current_type_vars();
        let (target, target_span, primitive_ast) = match &instanceof.pattern {
            java_lang::ast::InstanceofPattern::Type(ty) => (
                self.ast_type_ctx(ty, &ctx, &vars),
                ty.span(),
                ty.is_primitive(),
            ),
            java_lang::ast::InstanceofPattern::Pattern(Pattern::TypePattern(tp)) => (
                self.ast_type_ctx(&tp.ty, &ctx, &vars),
                tp.ty.span(),
                tp.ty.is_primitive(),
            ),
            java_lang::ast::InstanceofPattern::Pattern(Pattern::RecordPattern(rp)) => (
                self.ast_type_ctx(&rp.record_type, &ctx, &vars),
                rp.record_type.span(),
                rp.record_type.is_primitive(),
            ),
            _ => return,
        };
        let _ = target_span;
        if let ty::Ty::Class(class_ty) = ty::get(target)
            && !class_ty.args.is_empty()
            && !class_ty.args.iter().all(|&arg| {
                matches!(
                    ty::get(arg),
                    ty::Ty::Wildcard {
                        kind: ty::WildKind::Unbounded,
                        ..
                    }
                )
            })
        {
            let source_is_parameterized_class = match ty::get(source) {
                ty::Ty::Class(source_class) => {
                    !source_class.name.ends_with(".Object")
                        && source_class.name.as_ref() != "java.lang.Object"
                        && !source_class.args.is_empty()
                }
                _ => false,
            };
            let checked = source_is_parameterized_class
                && (self.universe.is_subtype(target, source)
                    || self.universe.is_subtype(source, target));
            if !checked {
                self.report_span(
                    instanceof.span(),
                    "generic-instanceof",
                    "illegal generic type for instanceof".to_owned(),
                );
                return;
            }
        }
        if let ty::Ty::Array(element) = ty::get(target)
            && let ty::Ty::Class(inner) = ty::get(element)
            && !inner.args.is_empty()
        {
            self.report_span(
                instanceof.span(),
                "generic-instanceof",
                "illegal generic type for instanceof".to_owned(),
            );
            return;
        }
        if primitive_ast || ty::is_primitive(target) || ty::is_void(target) {
            self.report_span(
                instanceof.instanceof_span,
                "primitive-pattern",
                "primitive patterns are a preview feature and are disabled by default".to_owned(),
            );
            return;
        }
        if ty::is_unknown(source) {
            return;
        }
        if ty::is_primitive(source) || ty::is_void(source) {
            let from_text = Self::type_text(source);
            let to_text = Self::type_text(target);
            self.report_span(
                instanceof.span(),
                "incompatible-types",
                format!("incompatible types: {from_text} cannot be converted to {to_text}"),
            );
            return;
        }
        if !self.is_castable(source, target) {
            let from_text = Self::type_text(source);
            let to_text = Self::type_text(target);
            self.report_span(
                instanceof.span(),
                "incompatible-types",
                format!("incompatible types: {from_text} cannot be converted to {to_text}"),
            );
        }
    }

    pub(super) fn check_this_or_super(&mut self, span: Span, keyword: &str) {
        if self.in_static {
            self.report_span(
                span,
                "static-context",
                format!("non-static variable {keyword} cannot be referenced from a static context"),
            );
        }
    }

    pub(super) fn check_assignment(
        &mut self,
        assign: &java_lang::ast::AssignExpr,
        target_ty: TypeId,
        value_ty: TypeId,
    ) {
        use java_lang::ast::AssignOp;
        self.check_final_assignment_target(assign);
        if let AssignTarget::FieldAccess(access) = &assign.target
            && access.field.name == "length"
        {
            let receiver_ty = self.infer_expr(&access.target, None);
            if ty::array_element(receiver_ty).is_some() {
                self.report_span(
                    access.field.span(),
                    "assign-final",
                    "cannot assign a value to final variable length".to_owned(),
                );
                return;
            }
        }
        if ty::is_unknown(target_ty) || ty::is_unknown(value_ty) {
            return;
        }
        match assign.op.op.clone() {
            AssignOp::Assign => {
                if self.is_raw_unchecked_conversion(value_ty, target_ty)
                    && self.type_is_certain(value_ty)
                    && self.type_is_certain(target_ty)
                {
                    self.report_span_warning(
                        assign.value.span(),
                        "unchecked",
                        "unchecked conversion".to_owned(),
                    );
                }
                if !self.is_uncertain_method_result(&assign.value, value_ty, target_ty)
                    && !self.is_assignable_value(Some(&assign.value), value_ty, target_ty)
                {
                    self.report_incompatible(
                        &assign.value,
                        value_ty,
                        target_ty,
                        crate::diagnostics::ConversionContext::Assignment,
                    );
                }
            }
            op => {
                let left = self.numeric_operand_kind(target_ty);
                let right = self.numeric_operand_kind(value_ty);
                let is_string = ty::class_name(target_ty)
                    .is_some_and(|name| name.as_ref() == "java.lang.String");
                let bool_l = target_ty == ty::prim(Prim::Boolean)
                    || ty::class_name(target_ty)
                        .is_some_and(|name| name.as_ref() == "java.lang.Boolean");
                let bool_r = value_ty == ty::prim(Prim::Boolean)
                    || ty::class_name(value_ty)
                        .is_some_and(|name| name.as_ref() == "java.lang.Boolean");
                let ok = match op {
                    AssignOp::AddAssign => {
                        is_string
                            || (matches!(left, Some(p) if p.is_numeric())
                                && matches!(right, Some(p) if p.is_numeric()))
                    }
                    AssignOp::SubAssign
                    | AssignOp::MulAssign
                    | AssignOp::DivAssign
                    | AssignOp::RemAssign => {
                        matches!(left, Some(p) if p.is_numeric())
                            && matches!(right, Some(p) if p.is_numeric())
                    }
                    AssignOp::AndAssign | AssignOp::OrAssign | AssignOp::XorAssign => {
                        (bool_l && bool_r)
                            || (matches!(left, Some(p) if p.is_integral())
                                && matches!(right, Some(p) if p.is_integral()))
                    }
                    AssignOp::LShiftAssign | AssignOp::RShiftAssign | AssignOp::URShiftAssign => {
                        matches!(left, Some(p) if p.is_integral())
                            && matches!(right, Some(p) if p.is_integral())
                    }
                    AssignOp::Assign => true,
                };
                if !ok && !ty::is_unknown(target_ty) && !ty::is_unknown(value_ty) {
                    self.report_span(
                        assign.op.span,
                        "bad-operands",
                        "bad operand types for compound assignment".to_owned(),
                    );
                }
            }
        }
    }

    fn check_final_assignment_target(&mut self, assign: &java_lang::ast::AssignExpr) {
        if let AssignTarget::Ident(ident) = &assign.target
            && let Some(binding) = self.lookup_local(&ident.name).cloned()
        {
            let key = binding.name_span;
            let site = self.mapped(assign.span().start(), assign.span().end());
            if !self.local_assign_sites.entry(key).or_default().insert(site) {
                return;
            }
            let count = self.local_assign_counts.get(&key).copied().unwrap_or(0);
            self.local_assign_counts
                .insert(key, count.saturating_add(1));
            self.local_assign_paths
                .entry(key)
                .or_default()
                .push(self.branch_path.clone());
        }
    }

    fn find_assignment_field(&self, name: &str, start: usize, end: usize) -> Option<FieldRecord> {
        let (mapped_start, mapped_end) = self.mapped(start, end);
        if let Some(field) = self
            .analysis
            .fields
            .iter()
            .rev()
            .find(|f| f.name == name && f.name_start == mapped_start && f.name_end == mapped_end)
            .cloned()
        {
            return Some(field);
        }
        None
    }

    fn check_final_field_assignment(&mut self, field: &FieldRecord, span: Span) {
        let _ = (field, span, self.final_context_owner.as_deref());
    }

    pub(super) fn note_inc_dec(&mut self, expr: &Expr) {
        if let Expr::Ident(ident) = expr
            && let Some(binding) = self.lookup_local(&ident.name).cloned()
        {
            let key = binding.name_span;
            let site = self.mapped(expr.span().start(), expr.span().end());
            if !self.local_assign_sites.entry(key).or_default().insert(site) {
                return;
            }
            let count = self.local_assign_counts.get(&key).copied().unwrap_or(0);
            self.local_assign_counts
                .insert(key, count.saturating_add(1));
            self.local_assign_paths
                .entry(key)
                .or_default()
                .push(self.branch_path.clone());
        }
    }

    pub(super) fn note_local_capture(&mut self, name: &str, binding: &Binding) {
        let Some(&lambda_span) = self.lambda_stack.last() else {
            return;
        };
        if binding.name_span.0 < lambda_span.start() {
            self.lambda_captures
                .push((lambda_span, name.to_owned(), binding.name_span));
        }
    }

    pub(super) fn finish_diagnostics(&mut self, unit: &CompilationUnit) {
        let captures = std::mem::take(&mut self.lambda_captures);
        let mut seen: HashSet<(usize, usize, (usize, usize))> = HashSet::new();
        for (span, _name, binding_span) in captures {
            if !seen.insert((span.start(), span.end(), binding_span)) {
                continue;
            }
            if !self.local_is_effectively_final(binding_span) {
                self.report_span(
                    span,
                    "effectively-final",
                    "local variables referenced from a lambda expression must be final or effectively final"
                        .to_owned(),
                );
            }
        }
        self.check_exceptions(unit);
        self.check_deprecations(unit);
        if std::env::var_os("ARRO_JLS_CERTAINTY_STATS").is_some() {
            eprintln!(
                "CERT_STATS assign={} method={} call={} old_cross_removed={}",
                self.cert_assign_skip,
                self.cert_method_skip,
                self.cert_call_skip,
                self.cert_old_cross
            );
        }
    }

    fn is_raw_unchecked_conversion(&self, from: TypeId, to: TypeId) -> bool {
        match (ty::get(from), ty::get(to)) {
            (ty::Ty::Class(a), ty::Ty::Class(b)) => {
                a.name == b.name && a.args.is_empty() && !b.args.is_empty()
            }
            _ => false,
        }
    }

    fn type_has_raw_generic_arg(&mut self, ty: TypeId) -> bool {
        if let ty::Ty::Class(class_ty) = ty::get(ty) {
            for &arg in &class_ty.args {
                if let ty::Ty::Class(inner) = ty::get(arg) {
                    if inner.args.is_empty()
                        && self
                            .universe
                            .class_info(&inner.name)
                            .is_some_and(|info| !info.type_params.is_empty())
                    {
                        return true;
                    }
                    if self.type_has_raw_generic_arg(arg) {
                        return true;
                    }
                } else if self.type_has_raw_generic_arg(arg) {
                    return true;
                }
            }
        }
        false
    }

    fn is_uncertain_method_result(&mut self, expr: &Expr, from: TypeId, to: TypeId) -> bool {
        if let Expr::NewClass(new_class) = expr {
            let diamond = new_class
                .class_type
                .segments
                .last()
                .and_then(|segment| segment.args.as_ref())
                .is_some_and(|args| args.args.is_empty());
            if diamond && (type_contains_open_var(from) || type_contains_open_var(to)) {
                return true;
            }
            return false;
        }
        self.is_uncertain_method_result_inner(expr, from, to)
    }

    fn is_uncertain_method_result_inner(&mut self, expr: &Expr, from: TypeId, to: TypeId) -> bool {
        if matches!(
            expr,
            Expr::Literal(_) | Expr::Ident(_) | Expr::This(_) | Expr::Super(_)
        ) {
            return false;
        }
        if matches!(expr, Expr::Cast(_))
            && !type_has_uncertain_component(from)
            && !type_has_uncertain_component(to)
        {
            return false;
        }
        if !(type_has_generic_shape(from) || type_has_generic_shape(to)) {
            return false;
        }
        if type_contains_open_var(from)
            || type_contains_open_var(to)
            || !self.type_is_certain(from)
            || !self.type_is_certain(to)
        {
            self.cert_method_skip += 1;
            return true;
        }
        let result = match (ty::class_of(from), ty::class_of(to)) {
            (Some(a), Some(b)) if a.name == b.name => {
                self.type_has_raw_generic_arg(from)
                    || self.type_has_raw_generic_arg(to)
                    || (a.args.iter().all(|&arg| {
                        ty::class_name(arg).is_some_and(|name| name.as_ref() == "java.lang.Object")
                    }) && !b.args.iter().all(|&arg| {
                        ty::class_name(arg).is_some_and(|name| name.as_ref() == "java.lang.Object")
                    }))
            }
            _ => {
                self.cert_old_cross += 1;
                false
            }
        };
        if result {
            self.cert_method_skip += 1;
        }
        result
    }

    fn check_deprecations(&mut self, unit: &CompilationUnit) {
        let mut names: HashSet<String> = HashSet::new();
        fn visit(decl: &TypeDecl, names: &mut HashSet<String>) {
            let mods_deprecated = |mods: &[Modifier]| {
                mods.iter().any(|m| match m {
                    Modifier::Annotation(a) => a.path().last_ident().name == "Deprecated",
                    _ => false,
                })
            };
            match decl {
                TypeDecl::Class(c) => {
                    if mods_deprecated(&c.modifiers) {
                        names.insert(c.name.name.clone());
                    }
                    for m in &c.body.declarations {
                        match m {
                            ClassBodyDecl::Field(f) if mods_deprecated(&f.modifiers) => {
                                for d in &f.declarators {
                                    if let Some(n) = &d.name {
                                        names.insert(n.name.clone());
                                    }
                                }
                            }
                            ClassBodyDecl::Method(md) if mods_deprecated(&md.modifiers) => {
                                names.insert(md.name.name.clone());
                            }
                            ClassBodyDecl::Constructor(cd) if mods_deprecated(&cd.modifiers) => {
                                names.insert(cd.name.name.clone());
                            }
                            ClassBodyDecl::Class(inner) => {
                                visit(&TypeDecl::Class(inner.clone()), names)
                            }
                            ClassBodyDecl::Interface(inner) => {
                                visit(&TypeDecl::Interface(inner.clone()), names)
                            }
                            ClassBodyDecl::Enum(inner) => {
                                visit(&TypeDecl::Enum(inner.clone()), names)
                            }
                            ClassBodyDecl::Record(inner) => {
                                visit(&TypeDecl::Record(inner.clone()), names)
                            }
                            _ => {}
                        }
                    }
                }
                TypeDecl::Interface(i) => {
                    if mods_deprecated(&i.modifiers) {
                        names.insert(i.name.name.clone());
                    }
                    for m in &i.body.members {
                        match m {
                            InterfaceMemberDecl::Method(md) if mods_deprecated(&md.modifiers) => {
                                names.insert(md.name.name.clone());
                            }
                            InterfaceMemberDecl::Class(inner) => {
                                visit(&TypeDecl::Class(inner.clone()), names)
                            }
                            InterfaceMemberDecl::Interface(inner) => {
                                visit(&TypeDecl::Interface(inner.clone()), names)
                            }
                            InterfaceMemberDecl::Field(f) if mods_deprecated(&f.modifiers) => {
                                for d in &f.declarators {
                                    if let Some(n) = &d.name {
                                        names.insert(n.name.clone());
                                    }
                                }
                            }
                            InterfaceMemberDecl::Enum(inner) => {
                                visit(&TypeDecl::Enum(inner.clone()), names)
                            }
                            InterfaceMemberDecl::Record(inner) => {
                                visit(&TypeDecl::Record(inner.clone()), names)
                            }
                            _ => {}
                        }
                    }
                }
                TypeDecl::Enum(e) => {
                    if mods_deprecated(&e.modifiers) {
                        names.insert(e.name.name.clone());
                    }
                }
                TypeDecl::Record(r) => {
                    if mods_deprecated(&r.modifiers) {
                        names.insert(r.name.name.clone());
                    }
                }
                _ => {}
            }
        }
        if let java_lang::ast::CompilationUnitKind::Ordinary { type_decls, .. } = &unit.kind {
            for decl in type_decls {
                visit(decl, &mut names);
            }
        }
        if names.is_empty() {
            return;
        }
        let calls = self.analysis.calls.clone();
        for call in calls {
            if names.contains(&call.name) {
                self.report_span_original_warning(
                    Span::new(call.name_start, call.name_end),
                    "deprecated",
                    format!("{} is deprecated", call.name),
                );
            }
        }
        let fields = self.analysis.fields.clone();
        for field in fields {
            if names.contains(&field.name) {
                self.report_span_original_warning(
                    Span::new(field.name_start, field.name_end),
                    "deprecated",
                    format!("{} is deprecated", field.name),
                );
            }
        }
    }

    fn is_checked_exception(&mut self, ty_id: TypeId) -> bool {
        if ty::is_unknown(ty_id) || ty::is_void(ty_id) || ty::is_null(ty_id) {
            return false;
        }
        if ty::is_primitive(ty_id) {
            return false;
        }
        let Some(class_ty) = ty::class_of(ty_id) else {
            return false;
        };
        if self.universe.class_info(&class_ty.name).is_none() {
            return false;
        }
        let throwable = ty::class("java.lang.Throwable", Vec::new());
        if !self.universe.is_subtype(ty_id, throwable) {
            return false;
        }
        let runtime = ty::class("java.lang.RuntimeException", Vec::new());
        let error = ty::class("java.lang.Error", Vec::new());
        !self.universe.is_subtype(ty_id, runtime) && !self.universe.is_subtype(ty_id, error)
    }

    fn resolve_ast_type_simple(&mut self, ast_ty: &Type) -> TypeId {
        let ctx = self.type_validation_ctx(ast_ty.span().start());
        let vars = HashMap::new();
        self.ast_type_ctx(ast_ty, &ctx, &vars)
    }

    /// Builds a parse context whose enclosing type chain is the innermost
    /// document type containing `offset`, so simple nested type names resolve
    /// in catch clauses, throws clauses and try-with-resources.
    fn type_validation_ctx(&self, offset: usize) -> ParseContext {
        let mut best: Option<(usize, usize)> = None;
        for (index, ty) in self.model.types.iter().enumerate() {
            if ty.name.starts_with('<') {
                continue;
            }
            if ty.span_start <= offset && offset <= ty.span_end {
                let width = ty.span_end.saturating_sub(ty.span_start);
                if best.is_none_or(|(_, best_width)| width < best_width) {
                    best = Some((index, width));
                }
            }
        }
        let enclosing = best
            .map(|(index, _)| {
                let key = crate::semantic::canonical_type_key(self.model, index);
                let mut chain = vec![key.clone()];
                chain.extend(self.class_enclosing_chain(&key));
                chain
            })
            .unwrap_or_default();
        let mut ctx = self.parse_ctx_with(&enclosing, &[]);
        ctx.origin = ParseOrigin::Doc;
        ctx
    }

    fn resolve_type_text(&mut self, text: &str) -> TypeId {
        let ctx = ParseContext::new(&self.package, &self.imports, ParseOrigin::Doc);
        let vars = HashMap::new();
        self.universe.parse_type_string(text, &ctx, &vars)
    }

    fn local_type_at(&mut self, name: &str, offset: usize) -> Option<TypeId> {
        let local = self.model.resolve_local(name, offset)?;
        let display = local.type_display.clone();
        if display.is_empty() || display == "var" {
            return None;
        }
        let ty_id = self.resolve_type_text(&display);
        if ty::is_unknown(ty_id) {
            None
        } else {
            Some(ty_id)
        }
    }

    fn member_throws(&mut self, member: &ResolvedMember) -> Vec<TypeId> {
        let generic = !member.member.type_params.is_empty();
        member
            .member
            .throws
            .iter()
            .map(|&th| ty::substitute(th, &member.class_subst))
            .filter(|&th| !ty::is_unknown(th))
            .filter(|&th| {
                if generic
                    && ty::class_name(th).is_some_and(|name| {
                        matches!(name.as_ref(), "java.lang.Throwable" | "java.lang.Exception")
                    })
                {
                    return false;
                }
                true
            })
            .collect()
    }

    fn close_throws(&mut self, resource_ty: TypeId) -> Vec<TypeId> {
        let mut result = Vec::new();
        for member in self.universe.find_members(resource_ty, "close") {
            if member.member.is_method() && member.member.params.is_empty() {
                result.extend(self.member_throws(&member));
                break;
            }
        }
        result
    }

    fn is_auto_closeable(&mut self, ty_id: TypeId) -> bool {
        if ty::is_unknown(ty_id) {
            return true;
        }
        let auto = ty::class("java.lang.AutoCloseable", Vec::new());
        if self
            .universe
            .class_info("java.lang.AutoCloseable")
            .is_none()
        {
            return true;
        }
        self.universe.is_subtype(ty_id, auto)
    }

    fn check_exceptions(&mut self, unit: &CompilationUnit) {
        // Collect try statements and lambda expressions from the AST.
        let mut tries: Vec<TryStmt> = Vec::new();
        let mut lambdas: Vec<java_lang::Span> = Vec::new();
        collect_constructs(unit, &mut tries, &mut lambdas);
        let empty_vars = HashMap::new();
        // Method and constructor contexts.
        let mut contexts: Vec<ExcContext> = Vec::new();
        let signatures = self.model.signatures.clone();
        for signature in &signatures {
            let Some((start, end)) = signature.body_span else {
                continue;
            };
            let ctx = self.type_validation_ctx(start);
            let mut throws = Vec::new();
            for text in &signature.throws {
                let parsed = self.universe.parse_type_string(text, &ctx, &empty_vars);
                if !ty::is_unknown(parsed) {
                    throws.push(parsed);
                }
            }
            contexts.push(ExcContext {
                start,
                end,
                throws,
                opaque: false,
            });
        }
        // Lambda contexts use the functional interface's throws clause.
        let expr_records = self.analysis.exprs.clone();
        let lambda_targets = self.lambda_targets.clone();
        for lambda_span in &lambdas {
            let target = lambda_targets
                .get(&(lambda_span.start(), lambda_span.end()))
                .copied()
                .or_else(|| {
                    expr_records
                        .iter()
                        .find(|record| {
                            record.start == lambda_span.start() && record.end == lambda_span.end()
                        })
                        .map(|record| record.ty)
                })
                .unwrap_or_else(ty::unknown);
            let mut throws = Vec::new();
            let mut opaque = false;
            if let Some(class_ty) = ty::class_of(target) {
                if self.universe.class_info(&class_ty.name).is_none() {
                    opaque = true;
                }
            } else if ty::is_unknown(target) {
                opaque = true;
            }
            if !opaque
                && let Some(class_ty) = ty::class_of(target)
                && let Some(info) = self.universe.class_info(&class_ty.name)
            {
                let subst = info.type_vars_subst(&class_ty.args);
                for member in &info.members {
                    if member.kind == SymbolKind::Method
                        && member.is_abstract
                        && !is_object_signature(member)
                    {
                        for &th in &member.throws {
                            let th = ty::substitute(th, &subst);
                            if ty::is_unknown(th) || matches!(ty::get(th), ty::Ty::Var(_)) {
                                throws.push(ty::class("java.lang.Throwable", Vec::new()));
                            } else {
                                throws.push(th);
                            }
                        }
                    }
                }
            }
            contexts.push(ExcContext {
                start: lambda_span.start(),
                end: lambda_span.end(),
                throws,
                opaque,
            });
        }
        // Catch regions (one per catch clause alternative).
        let mut regions: Vec<CatchRegion> = Vec::new();
        let mut resource_checks: Vec<(Span, TypeId)> = Vec::new();
        let mut try_thrown: Vec<(usize, usize, Vec<TypeId>)> = Vec::new();
        tries.sort_by_key(|t| t.span().end().saturating_sub(t.span().start()));
        let call_records = self.analysis.calls.clone();
        let throw_records = self.throw_records.clone();
        for try_stmt in &tries {
            let (block_start, block_end, catches, resources, range_start) = match try_stmt {
                TryStmt::Basic { block, catches, .. } => (
                    block.brace_span.0.start(),
                    block.brace_span.1.end(),
                    catches,
                    &[][..],
                    block.brace_span.0.start(),
                ),
                TryStmt::TryWithResources {
                    block,
                    catches,
                    resources,
                    try_span,
                    ..
                } => (
                    block.brace_span.0.start(),
                    block.brace_span.1.end(),
                    catches,
                    resources.as_slice(),
                    try_span.start(),
                ),
            };
            let mut thrown: Vec<TypeId> = Vec::new();
            for (start, _end, exc) in &throw_records {
                if *start >= range_start && *start <= block_end {
                    thrown.push(*exc);
                }
            }
            for call in &call_records {
                if call.name_start >= range_start
                    && call.name_start <= block_end
                    && let Some(chosen) = &call.chosen
                {
                    thrown.extend(self.member_throws(chosen));
                }
            }
            for (inner_start, inner_end, inner_thrown) in &try_thrown {
                if *inner_start >= range_start
                    && *inner_end <= block_end
                    && (*inner_start != range_start || *inner_end != block_end)
                {
                    thrown.extend(inner_thrown.iter().copied());
                }
            }
            for resource in resources {
                let (span, resource_ty) = match resource {
                    TryResource::Decl(decl) => {
                        let span = match &decl.ty {
                            LocalVarType::Type(ast) => ast.span(),
                            LocalVarType::Var(span) => *span,
                        };
                        let ty_id = match &decl.ty {
                            LocalVarType::Type(ast) => self.resolve_ast_type_simple(ast),
                            LocalVarType::Var(_) => decl
                                .declarators
                                .first()
                                .and_then(|d| d.initializer.as_ref())
                                .and_then(|init| {
                                    expr_records
                                        .iter()
                                        .find(|record| {
                                            record.start == init.span().start()
                                                && record.end == init.span().end()
                                        })
                                        .map(|record| record.ty)
                                })
                                .unwrap_or_else(ty::unknown),
                        };
                        (span, ty_id)
                    }
                    TryResource::VarRef(ident) => {
                        let ty_id = self
                            .local_type_at(&ident.name, ident.span.start())
                            .unwrap_or_else(ty::unknown);
                        (ident.span(), ty_id)
                    }
                };
                if ty::is_unknown(resource_ty) {
                    continue;
                }
                if !self.is_auto_closeable(resource_ty) {
                    let text = Self::type_text(resource_ty);
                    self.report_span(
                        span,
                        "try-resource",
                        format!(
                            "incompatible types: try-with-resources not applicable to variable type {text}"
                        ),
                    );
                } else {
                    if let TryResource::VarRef(ident) = resource
                        && let Some(local) =
                            self.model.resolve_local(&ident.name, ident.span.start())
                    {
                        if !self.local_is_effectively_final((local.name_start, local.name_end)) {
                            self.report_span(
                                ident.span(),
                                "effectively-final",
                                "local variables referenced from a try-with-resources statement must be final or effectively final"
                                    .to_owned(),
                            );
                        }
                    }
                    let closes = self.close_throws(resource_ty);
                    for exc in &closes {
                        if self.is_checked_exception(*exc) {
                            thrown.push(*exc);
                            resource_checks.push((span, *exc));
                        }
                    }
                }
            }
            let opaque_throws = call_records.iter().any(|call| {
                call.name_start >= range_start
                    && call.name_start <= block_end
                    && call
                        .chosen
                        .as_ref()
                        .is_none_or(|chosen| !chosen.member.type_params.is_empty())
            });
            try_thrown.push((range_start, block_end, thrown.clone()));
            for catch in catches {
                let mut types = Vec::new();
                let mut unknown = false;
                for ast_ty in &catch.param.ty.types {
                    let parsed = self.resolve_ast_type_simple(ast_ty);
                    if ty::is_unknown(parsed) {
                        unknown = true;
                    } else {
                        types.push(parsed);
                    }
                }
                let throwable_ty = ty::class("java.lang.Throwable", Vec::new());
                if self.universe.class_info("java.lang.Throwable").is_some() {
                    for ast_ty in &catch.param.ty.types {
                        let parsed = self.resolve_ast_type_simple(ast_ty);
                        if !ty::is_unknown(parsed)
                            && !self.universe.is_subtype(parsed, throwable_ty)
                        {
                            let text = Self::type_text(parsed);
                            self.report_span(
                                ast_ty.span(),
                                "incompatible-types",
                                format!(
                                    "incompatible types: {text} cannot be converted to java.lang.Throwable"
                                ),
                            );
                        }
                    }
                }
                // Multi-catch alternatives must be disjoint.
                if types.len() > 1 {
                    let mut related = false;
                    for i in 0..types.len() {
                        for j in (i + 1)..types.len() {
                            if self.universe.is_subtype(types[i], types[j])
                                || self.universe.is_subtype(types[j], types[i])
                            {
                                related = true;
                            }
                        }
                    }
                    if related {
                        self.report_span(
                            catch.catch_span,
                            "multicatch",
                            "Alternatives in a multi-catch statement cannot be related by subclassing"
                                .to_owned(),
                        );
                    }
                }
                if !unknown {
                    for &catch_ty in &types {
                        if !self.is_checked_exception(catch_ty) {
                            continue;
                        }
                        let thrown_unknown =
                            opaque_throws || thrown.iter().any(|&t| ty::is_unknown(t));
                        if thrown_unknown {
                            continue;
                        }
                        let runtime_ty = ty::class("java.lang.RuntimeException", Vec::new());
                        if ty::class_of(catch_ty).is_some()
                            && self
                                .universe
                                .class_info("java.lang.RuntimeException")
                                .is_some()
                            && self.universe.is_subtype(runtime_ty, catch_ty)
                        {
                            continue;
                        }
                        let matches = thrown.iter().any(|&t| {
                            self.universe.is_subtype(t, catch_ty)
                                || self.universe.is_subtype(catch_ty, t)
                        });
                        if !matches {
                            let text = Self::type_text(catch_ty);
                            self.report_span(
                                catch.param.ty.types.first().map_or(catch.catch_span, |t| t.span()),
                                "unreachable-catch",
                                format!(
                                    "exception {text} is never thrown in body of corresponding try statement"
                                ),
                            );
                        }
                    }
                }
                for &catch_ty in &types {
                    regions.push(CatchRegion {
                        start: range_start,
                        end: block_end,
                        catch_type: catch_ty,
                        block_start,
                    });
                }
            }
        }
        // Check every explicit throw and resolved call for unhandled checked exceptions.
        let mut origins: Vec<(usize, usize, TypeId)> = Vec::new();
        for (start, end, exc) in &throw_records {
            origins.push((*start, *end, *exc));
        }
        for call in &call_records {
            if let Some(chosen) = &call.chosen {
                let throws = self.member_throws(chosen);
                let end = call.paren_end.max(call.name_end);
                for exc in throws {
                    origins.push((call.name_start, end, exc));
                }
            }
        }
        for (span, exc) in &resource_checks {
            origins.push((span.start(), span.end(), *exc));
        }
        let mut reported: HashSet<(usize, TypeId)> = HashSet::new();
        for (start, end, exc) in origins {
            if self.model.is_sneaky_throws_at(start) {
                continue;
            }
            if !self.is_checked_exception(exc) {
                continue;
            }
            if !reported.insert((start, exc)) {
                continue;
            }
            let offset = start;
            let context = contexts
                .iter()
                .filter(|ctx| ctx.start <= offset && offset <= ctx.end)
                .min_by_key(|ctx| ctx.end.saturating_sub(ctx.start));
            if context.is_some_and(|ctx| ctx.opaque) {
                continue;
            }
            let declared = context.map(|ctx| ctx.throws.as_slice()).unwrap_or(&[]);
            if declared
                .iter()
                .any(|&allowed| self.universe.is_subtype(exc, allowed))
            {
                continue;
            }
            let context_range = context
                .map(|ctx| (ctx.start, ctx.end))
                .unwrap_or((0, usize::MAX));
            let caught = regions.iter().any(|region| {
                region.block_start >= context_range.0
                    && region.end <= context_range.1
                    && offset >= region.start
                    && offset <= region.end
                    && self.universe.is_subtype(exc, region.catch_type)
            });
            if caught {
                continue;
            }
            let text = Self::type_text(exc);
            self.report_span_original(
                Span::new(start, end.max(start)),
                "checked-exception",
                format!("unreported exception {text}; must be caught or declared to be thrown"),
            );
        }
        // Implicit super() checked exceptions.
        let mut implicit_super = Vec::new();
        collect_implicit_super_calls(unit, &self.package, &mut implicit_super);
        for (span, owner_key, declared_throws) in implicit_super {
            if self.model.is_sneaky_throws_at(span.start()) {
                continue;
            }
            let Some(info) = self.universe.doc_classes.get(&owner_key).cloned() else {
                continue;
            };
            if info.kind != SymbolKind::Class {
                continue;
            }
            let Some(superclass) = info.superclass else {
                continue;
            };
            let Some(super_name) = ty::class_name(superclass) else {
                continue;
            };
            let Some(parent) = self.universe.class_info(&super_name) else {
                continue;
            };
            let mut parent_throws = Vec::new();
            let super_args: Vec<TypeId> = ty::class_of(superclass)
                .map(|class_ty| class_ty.args.clone())
                .unwrap_or_default();
            let parent_subst = parent.type_vars_subst(&super_args);
            for member in &parent.members {
                if member.is_constructor()
                    && (member.params.is_empty() || (member.is_varargs && member.params.len() == 1))
                {
                    for &th in &member.throws {
                        let th = ty::substitute(th, &parent_subst);
                        parent_throws.push(th);
                    }
                    break;
                }
            }
            let mut declared = Vec::new();
            let vars = HashMap::new();
            let ctx = self.type_validation_ctx(span.start());
            for ast_ty in &declared_throws {
                let parsed = self.ast_type_ctx(ast_ty, &ctx, &vars);
                declared.push(parsed);
            }
            for exc in parent_throws {
                if !self.is_checked_exception(exc) {
                    continue;
                }
                if declared
                    .iter()
                    .any(|&allowed| self.universe.is_subtype(exc, allowed))
                {
                    continue;
                }
                let text = Self::type_text(exc);
                self.report_span(
                    span,
                    "checked-exception",
                    format!("unreported exception {text}; must be caught or declared to be thrown"),
                );
            }
        }
    }

    fn numeric_operand_kind(&mut self, ty_id: TypeId) -> Option<Prim> {
        let unboxed = self.unbox(ty_id);
        ty::prim_of(unboxed)
    }

    pub(super) fn check_binary(
        &mut self,
        binary: &java_lang::ast::BinaryExpr,
        left: TypeId,
        right: TypeId,
    ) {
        use java_lang::ast::BinOp;
        if ty::is_void(left) || ty::is_void(right) {
            self.report_expr(
                &Expr::Binary(binary.clone()),
                "void-not-allowed",
                "'void' type not allowed here".to_owned(),
            );
            return;
        }
        if ty::is_unknown(left) || ty::is_unknown(right) {
            return;
        }
        let left_unresolved_class = ty::class_of(left).is_some_and(|class_ty| {
            ty::prim_of(left).is_none()
                && (self.universe.class_info(&class_ty.name).is_none()
                    || !self.universe.hierarchy_complete(&class_ty.name))
        });
        let right_unresolved_class = ty::class_of(right).is_some_and(|class_ty| {
            ty::prim_of(right).is_none()
                && (self.universe.class_info(&class_ty.name).is_none()
                    || !self.universe.hierarchy_complete(&class_ty.name))
        });
        let operand_opaque = |ty_id: TypeId| {
            ty::is_unknown(ty_id)
                || ty::class_name(ty_id).is_some_and(|name| name.as_ref() == "java.lang.Object")
                || matches!(
                    ty::get(ty_id),
                    ty::Ty::Var(_) | ty::Ty::Wildcard { .. } | ty::Ty::Intersection(_)
                )
        };
        if operand_opaque(left)
            || operand_opaque(right)
            || left_unresolved_class
            || right_unresolved_class
        {
            return;
        }
        let left_boxed = self.numeric_operand_kind(left);
        let right_boxed = self.numeric_operand_kind(right);
        let is_string = |ty_id: TypeId| {
            ty::class_name(ty_id).is_some_and(|name| name.as_ref() == "java.lang.String")
        };
        let is_boolean = |ty_id: TypeId| {
            ty_id == ty::prim(Prim::Boolean)
                || ty::class_name(ty_id).is_some_and(|name| name.as_ref() == "java.lang.Boolean")
        };
        let bad = |engine: &mut Self, op: &str| {
            engine.report_span(
                binary.op.span,
                "bad-operands",
                format!("bad operand types for binary operator '{op}'"),
            );
        };
        match binary.op.op {
            BinOp::Add => {
                if is_string(left) || is_string(right) {
                    return;
                }
                if !matches!(left_boxed, Some(p) if p.is_numeric())
                    || !matches!(right_boxed, Some(p) if p.is_numeric())
                {
                    bad(self, "+");
                }
            }
            BinOp::Sub | BinOp::Mul | BinOp::Div | BinOp::Rem => {
                if !matches!(left_boxed, Some(p) if p.is_numeric())
                    || !matches!(right_boxed, Some(p) if p.is_numeric())
                {
                    let op = match binary.op.op {
                        BinOp::Sub => "-",
                        BinOp::Mul => "*",
                        BinOp::Div => "/",
                        _ => "%",
                    };
                    bad(self, op);
                }
            }
            BinOp::And | BinOp::Or | BinOp::Xor => {
                let bool_ok = is_boolean(left) && is_boolean(right);
                let int_ok = matches!(left_boxed, Some(p) if p.is_integral())
                    && matches!(right_boxed, Some(p) if p.is_integral());
                if !bool_ok && !int_ok {
                    bad(self, "&");
                }
            }
            BinOp::LShift | BinOp::RShift | BinOp::URShift => {
                if !matches!(left_boxed, Some(p) if p.is_integral())
                    || !matches!(right_boxed, Some(p) if p.is_integral())
                {
                    bad(self, "<<");
                }
            }
            BinOp::LAnd | BinOp::LOr => {
                if !is_boolean(left) || !is_boolean(right) {
                    bad(
                        self,
                        if matches!(binary.op.op, BinOp::LAnd) {
                            "&&"
                        } else {
                            "||"
                        },
                    );
                }
            }
            BinOp::Lt | BinOp::Gt | BinOp::Le | BinOp::Ge => {
                if !matches!(left_boxed, Some(p) if p.is_numeric())
                    || !matches!(right_boxed, Some(p) if p.is_numeric())
                {
                    bad(self, "<");
                }
            }
            BinOp::Eq | BinOp::Ne => {
                let ok = if ty::is_null(left) || ty::is_null(right) {
                    !(ty::is_primitive(left) || ty::is_primitive(right))
                        || ty::is_null(left) == ty::is_null(right)
                } else if left_boxed.is_some() && right_boxed.is_some() {
                    let lp = left_boxed.unwrap();
                    let rp = right_boxed.unwrap();
                    (lp == Prim::Boolean) == (rp == Prim::Boolean)
                } else if left_boxed.is_some() || right_boxed.is_some() {
                    let (prim, other) = if left_boxed.is_some() {
                        (left_boxed.unwrap(), right)
                    } else {
                        (right_boxed.unwrap(), left)
                    };
                    if ty::is_primitive(other) {
                        false
                    } else if let Some(unboxed) = ty::unboxed_type(other) {
                        unboxed == ty::prim(prim)
                            || (prim.is_numeric()
                                && ty::prim_of(unboxed).is_some_and(Prim::is_numeric))
                    } else {
                        false
                    }
                } else {
                    true
                };
                if !ok {
                    self.report_span(
                        binary.op.span,
                        "incomparable-types",
                        "incomparable types".to_owned(),
                    );
                }
            }
        }
    }

    pub(super) fn check_unary(&mut self, unary: &java_lang::ast::UnaryExpr, operand: TypeId) {
        use java_lang::ast::UnaryOp;
        if ty::is_unknown(operand) {
            return;
        }
        if matches!(
            ty::get(operand),
            ty::Ty::Var(_) | ty::Ty::Wildcard { .. } | ty::Ty::Intersection(_)
        ) || !self.type_is_certain(operand)
        {
            return;
        }
        if ty::is_void(operand) {
            self.report_span(
                unary.span(),
                "void-not-allowed",
                "'void' type not allowed here".to_owned(),
            );
            return;
        }
        let unboxed = self.unbox(operand);
        let prim = ty::prim_of(unboxed);
        match unary.op {
            UnaryOp::Not => {
                if prim != Some(Prim::Boolean) {
                    self.report_span(
                        unary.op_span,
                        "bad-operand",
                        format!(
                            "bad operand type {} for unary operator '!'",
                            Self::type_text(operand)
                        ),
                    );
                }
            }
            UnaryOp::Neg | UnaryOp::BitNot => {
                let ok = match prim {
                    Some(p) if matches!(unary.op, UnaryOp::Neg) => p.is_numeric(),
                    Some(p) => p.is_integral(),
                    None => false,
                };
                if !ok {
                    let op = if matches!(unary.op, UnaryOp::Neg) {
                        "-"
                    } else {
                        "~"
                    };
                    self.report_span(
                        unary.op_span,
                        "bad-operand",
                        format!(
                            "bad operand type {} for unary operator '{op}'",
                            Self::type_text(operand)
                        ),
                    );
                }
            }
            UnaryOp::PreInc | UnaryOp::PostInc | UnaryOp::PreDec | UnaryOp::PostDec => {
                if !matches!(prim, Some(p) if p.is_numeric()) {
                    self.report_span(
                        unary.op_span,
                        "bad-operand",
                        format!(
                            "bad operand type {} for unary operator",
                            Self::type_text(operand)
                        ),
                    );
                }
            }
        }
    }

    pub(super) fn check_conditional(
        &mut self,
        conditional: &java_lang::ast::ConditionalExpr,
        then_ty: TypeId,
        else_ty: TypeId,
        _expected: Option<TypeId>,
    ) {
        if ty::is_unknown(then_ty) || ty::is_unknown(else_ty) {
            return;
        }
        if ty::is_void(then_ty) || ty::is_void(else_ty) {
            self.report_span(
                conditional.span(),
                "conditional-type",
                "incompatible types: bad type in conditional expression".to_owned(),
            );
        }
        // Every pair of non-void branch types is valid in a conditional
        // expression: primitives box when the other branch is a reference or
        // boolean, and the result is their lub. Target incompatibilities are
        // reported on the surrounding conversion.
    }
}

fn parse_int_literal(raw: &str) -> Option<i64> {
    let mut text = raw.trim().replace('_', "");
    if text.ends_with(['l', 'L']) {
        if text.starts_with("0x") || text.starts_with("0X") {
            // suffix handled below
        }
        text.pop();
    }
    let (radix, digits) =
        if let Some(rest) = text.strip_prefix("0x").or_else(|| text.strip_prefix("0X")) {
            (16, rest)
        } else if let Some(rest) = text.strip_prefix("0b").or_else(|| text.strip_prefix("0B")) {
            (2, rest)
        } else if text.len() > 1 && text.starts_with('0') {
            (8, &text[1..])
        } else {
            (10, text.as_str())
        };
    let suffix_long = raw.trim().ends_with(['l', 'L']);
    let value = i64::from_str_radix(digits, radix).ok()?;
    if !suffix_long && radix != 10 && value >= 0 && value <= u32::MAX as i64 {
        Some(i64::from(value as u32 as i32))
    } else {
        Some(value)
    }
}

fn ident_spans_of(expr: &Expr, name: &str) -> Vec<Span> {
    let mut out = Vec::new();
    collect_idents(expr, name, &mut out, 0);
    out
}

fn collect_idents(expr: &Expr, name: &str, out: &mut Vec<Span>, depth: usize) {
    if depth > 12 || out.len() > 1 {
        return;
    }
    match expr {
        Expr::Ident(ident) if ident.name == name => out.push(ident.span()),
        Expr::Paren { expr, .. } => collect_idents(expr, name, out, depth + 1),
        Expr::Unary(unary) => collect_idents(&unary.expr, name, out, depth + 1),
        Expr::Binary(binary) => {
            collect_idents(&binary.left, name, out, depth + 1);
            collect_idents(&binary.right, name, out, depth + 1);
        }
        Expr::Assign(assign) => collect_idents(&assign.value, name, out, depth + 1),
        Expr::Conditional(c) => {
            collect_idents(&c.cond, name, out, depth + 1);
            collect_idents(&c.then_expr, name, out, depth + 1);
            collect_idents(&c.else_expr, name, out, depth + 1);
        }
        Expr::FieldAccess(access) => collect_idents(&access.target, name, out, depth + 1),
        Expr::ArrayAccess(access) => {
            collect_idents(&access.array, name, out, depth + 1);
            collect_idents(&access.index, name, out, depth + 1);
        }
        Expr::Cast(cast) => collect_idents(&cast.expr, name, out, depth + 1),
        Expr::MethodCall(call) => {
            if let Some(receiver) = &call.receiver {
                collect_idents(receiver, name, out, depth + 1);
            }
            for arg in &call.args {
                collect_idents(arg, name, out, depth + 1);
            }
        }
        _ => {}
    }
}

fn read_ident_spans_of(expr: &Expr, name: &str) -> Vec<Span> {
    let mut out = Vec::new();
    collect_read_idents(expr, name, &mut out, 0);
    out
}

fn collect_read_idents(expr: &Expr, name: &str, out: &mut Vec<Span>, depth: usize) {
    if depth > 12 || out.len() > 1 {
        return;
    }
    match expr {
        Expr::Ident(ident) if ident.name == name => out.push(ident.span()),
        Expr::Paren { expr, .. } => collect_read_idents(expr, name, out, depth + 1),
        Expr::Unary(unary) => {
            if !matches!(
                unary.op,
                java_lang::ast::UnaryOp::PreInc
                    | java_lang::ast::UnaryOp::PostInc
                    | java_lang::ast::UnaryOp::PreDec
                    | java_lang::ast::UnaryOp::PostDec
            ) {
                collect_read_idents(&unary.expr, name, out, depth + 1);
            }
        }
        Expr::Binary(binary) => {
            collect_read_idents(&binary.left, name, out, depth + 1);
            collect_read_idents(&binary.right, name, out, depth + 1);
        }
        Expr::Assign(assign) => collect_read_idents(&assign.value, name, out, depth + 1),
        Expr::Conditional(c) => {
            collect_read_idents(&c.cond, name, out, depth + 1);
            collect_read_idents(&c.then_expr, name, out, depth + 1);
            collect_read_idents(&c.else_expr, name, out, depth + 1);
        }
        Expr::FieldAccess(access) => collect_read_idents(&access.target, name, out, depth + 1),
        Expr::ArrayAccess(access) => {
            collect_read_idents(&access.array, name, out, depth + 1);
            collect_read_idents(&access.index, name, out, depth + 1);
        }
        Expr::Cast(cast) => collect_read_idents(&cast.expr, name, out, depth + 1),
        Expr::MethodCall(call) => {
            if let Some(receiver) = &call.receiver {
                collect_read_idents(receiver, name, out, depth + 1);
            }
            for arg in &call.args {
                collect_read_idents(arg, name, out, depth + 1);
            }
        }
        Expr::NewClass(new_class) => {
            for arg in &new_class.args {
                collect_read_idents(arg, name, out, depth + 1);
            }
        }
        _ => {}
    }
}

fn parse_char_literal(raw: &str) -> Option<i64> {
    let text = raw.trim_matches(char::from(39));
    let mut chars = text.chars();
    let first = chars.next()?;
    if first as u32 != 92 {
        return Some(first as i64);
    }
    let escape = chars.next()?;
    Some(match escape as u32 {
        110 => 10,
        116 => 9,
        114 => 13,
        98 => 8,
        102 => 12,
        115 => 32,
        117 => {
            let hex: String = chars.take(4).collect();
            i64::from_str_radix(&hex, 16).ok()?
        }
        code if (48..=55).contains(&code) => {
            let mut value = code as i64 - 48;
            for next in chars.take(2) {
                let next_code = next as u32;
                if (48..=55).contains(&next_code) {
                    value = value * 8 + (next_code as i64 - 48);
                }
            }
            value
        }
        code => code as i64,
    })
}
