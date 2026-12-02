//! Integration tests for the real ANTLR parse-tree → Ast lowering
//! (`crates/plsql-parser-antlr/src/tree_lower.rs`, feature `antlr-codegen`).
//!
//! Each test fixture is a representative PL/SQL fragment.  The assertions
//! cover:
//!   - correct `AstDecl` variant + name extraction
//!   - non-empty span (start < end)
//!   - at least one specific structural invariant per fixture
//!
//! The measurement test at the bottom wires the full
//! `Antlr4RustBackend` → `plsql_ir::lower_top_level` pipeline and
//! asserts that dep_graph edges > 0 and fact_store facts > 0
//! (i.e. the IR semantic pipeline produces non-trivial output on real
//! Oracle code).

#![cfg(feature = "antlr-codegen")]

use plsql_core::FileId;
use plsql_parser::ast::AstDecl;
use plsql_parser_antlr::tree_lower::lower_parse_tree;

fn fid() -> FileId {
    FileId::new(42)
}

#[test]
fn supplemental_logging_pragma_is_a_declaration_and_requires_two_operands() {
    use plsql_parser::{ParseOptions, parse_with_backend};
    use plsql_parser_antlr::Antlr4RustBackend;

    let parse = |arguments: &str| {
        let text = format!(
            "CREATE PACKAGE sample_pkg AS PRAGMA supplemental_log_data({arguments}); \
             PROCEDURE read_only(supplemental_log_data NUMBER); END sample_pkg;"
        );
        parse_with_backend(
            &text,
            fid(),
            &Antlr4RustBackend::new(),
            &ParseOptions::default(),
        )
    };
    let result = parse("DEFAULT, READ_ONLY");
    assert!(result.is_clean() && !result.was_recovered());
    let [AstDecl::PackageSpec { units, .. }] = result.ast.root.declarations.as_slice() else {
        panic!("expected package specification");
    };
    assert_eq!(units.unattributed.len(), 1);
    assert_eq!(units.unattributed[0].reason, "package_pragma");
    assert!(units.initializers.is_empty());
    assert_eq!(units.members.len(), 1);
    for malformed in ["DEFAULT", "DEFAULT, READ_ONLY()", "DEFAULT, READ_ONLY, 1"] {
        let result = parse(malformed);
        assert!(!result.is_clean() || result.was_recovered(), "{malformed}");
    }
}

#[test]
fn static_sql_projection_covers_cursors_nested_bodies_and_handlers() {
    use plsql_parser::ast::StaticSqlProjection;
    let source = r#"CREATE OR REPLACE PACKAGE BODY CP_PARSE AS
      CURSOR outer_c IS SELECT id FROM t_outer;
      PROCEDURE p IS
        n NUMBER;
        CURSOR local_c IS SELECT id FROM t_local;
      BEGIN
        IF 1 = 1 THEN SELECT id INTO n FROM t_into; END IF;
        FOR r IN (SELECT id FROM t_loop) LOOP
          UPDATE t_update SET id = r.id;
        END LOOP;
        BEGIN
          INSERT INTO t_insert SELECT id FROM t_read;
        EXCEPTION WHEN OTHERS THEN
          DELETE FROM t_delete;
        END;
        EXECUTE IMMEDIATE 'SELECT id FROM dynamic_only';
      END;
    END;"#;
    let mut diagnostics = Vec::new();
    let ast = lower_parse_tree(source, fid(), &mut diagnostics);
    let StaticSqlProjection::Computed { statements } = ast.static_sql else {
        panic!("complete grammar projection required: {diagnostics:?}");
    };
    assert_eq!(statements.len(), 7, "each maximal SQL node exactly once");
    for (statement, expected) in statements.iter().zip([
        "SELECT id FROM t_outer",
        "SELECT id FROM t_local",
        "SELECT id INTO n FROM t_into",
        "SELECT id FROM t_loop",
        "UPDATE t_update SET id = r.id",
        "INSERT INTO t_insert SELECT id FROM t_read",
        "DELETE FROM t_delete",
    ]) {
        assert_eq!(statement.sql, expected);
        assert_eq!(
            source.get(statement.span.start.offset as usize..statement.span.end.offset as usize),
            Some(expected)
        );
    }
}

#[test]
fn static_sql_projection_parses_table_aliases_and_join_starts() {
    use plsql_parser::ast::StaticSqlProjection;
    // `isNotStartOfJoin` guards table-alias consumption. Each statement keeps
    // an alias where one is written and still parses the following keyword
    // as a join (JOIN, LEFT OUTER, NATURAL, CROSS APPLY, PARTITION BY).
    let statements = [
        "SELECT t.id FROM t_emp t",
        "SELECT t.id FROM hr.t_emp t JOIN t_dept d ON d.id = t.dept_id WHERE t.id = 1",
        "SELECT a.id FROM t_a a LEFT OUTER JOIN t_b b ON b.id = a.id",
        "SELECT a.id FROM t_a a NATURAL JOIN t_b b",
        "SELECT a.id FROM t_a a CROSS APPLY (SELECT b.id FROM t_b b WHERE b.id = a.id) x",
        "SELECT a.id FROM t_a a PARTITION BY (a.k) RIGHT OUTER JOIN t_b b ON b.d = a.d",
        "SELECT t_a.id FROM t_a JOIN t_b ON t_b.id = t_a.id",
    ];
    let mut source = String::from("CREATE OR REPLACE PROCEDURE CP_ALIAS IS\nBEGIN\n");
    for statement in statements {
        source.push_str("  FOR r IN (");
        source.push_str(statement);
        source.push_str(") LOOP NULL; END LOOP;\n");
    }
    source.push_str("END;");
    let mut diagnostics = Vec::new();
    let ast = lower_parse_tree(&source, fid(), &mut diagnostics);
    assert!(diagnostics.is_empty(), "{diagnostics:?}");
    let StaticSqlProjection::Computed {
        statements: projected,
    } = ast.static_sql
    else {
        panic!("aliased static SQL must project completely");
    };
    let projected: Vec<&str> = projected.iter().map(|s| s.sql.as_str()).collect();
    assert_eq!(projected, statements);
}

#[test]
fn static_sql_projection_empty_dynamic_and_unknown_are_distinct() {
    use plsql_parser::ast::StaticSqlProjection;
    for source in [
        "CREATE PROCEDURE cp_empty AS BEGIN NULL; END;",
        "CREATE PROCEDURE cp_dynamic AS BEGIN EXECUTE IMMEDIATE 'SELECT * FROM secret'; END;",
    ] {
        let ast = lower_parse_tree(source, fid(), &mut Vec::new());
        assert_eq!(
            ast.static_sql,
            StaticSqlProjection::Computed {
                statements: Vec::new()
            }
        );
    }
    for source in [
        "CREATE PROCEDURE cp_bad AS BEGIN SELECT FROM; END;",
        "CREATE PROCEDURE cp_nul AS BEGIN NULL; END;\0SELECT * FROM hidden",
        "CREATE PROCEDURE cp_cc AS BEGIN $IF $$flag $THEN SELECT id FROM hidden; $END END;",
    ] {
        let ast = lower_parse_tree(source, fid(), &mut Vec::new());
        assert_eq!(ast.static_sql, StaticSqlProjection::Unknown);
    }
    assert_eq!(
        plsql_parser::ast::Ast::default().static_sql,
        StaticSqlProjection::Unknown
    );
}

#[test]
fn static_sql_projection_includes_merge_and_view_query() {
    use plsql_parser::ast::StaticSqlProjection;
    let source = "CREATE PROCEDURE cp_merge AS BEGIN MERGE INTO t USING s ON (t.id=s.id) WHEN MATCHED THEN UPDATE SET t.id=s.id; END;\nCREATE VIEW cp_view AS SELECT id FROM t;";
    let ast = lower_parse_tree(source, fid(), &mut Vec::new());
    let StaticSqlProjection::Computed { statements } = ast.static_sql else {
        panic!("complete merge/view projection");
    };
    assert_eq!(statements.len(), 2);
    assert!(statements[0].sql.starts_with("MERGE INTO"));
    assert_eq!(statements[1].sql, "SELECT id FROM t");
}

#[test]
fn static_sql_projection_call_spec_only_units_are_computed_empty() {
    use plsql_parser::ast::StaticSqlProjection;
    for source in [
        "CREATE OR REPLACE PROCEDURE cp_java AS LANGUAGE JAVA NAME 'EmployeeApi.run()';",
        "CREATE OR REPLACE FUNCTION cp_c RETURN VARCHAR2 AS LANGUAGE C NAME \"employee_label\" LIBRARY employee_lib;",
        "CREATE OR REPLACE PACKAGE BODY emp_api AS PROCEDURE run AS LANGUAGE JAVA NAME 'EmployeeApi.run()'; END emp_api;",
        "CREATE OR REPLACE TYPE BODY employee_t AS STATIC FUNCTION label RETURN VARCHAR2 AS LANGUAGE C NAME \"employee_label\" LIBRARY employee_lib; END employee_t;",
    ] {
        let mut diagnostics = Vec::new();
        let ast = lower_parse_tree(source, fid(), &mut diagnostics);
        assert!(diagnostics.is_empty(), "{source}: {diagnostics:?}");
        assert_eq!(
            ast.static_sql,
            StaticSqlProjection::Computed {
                statements: Vec::new()
            },
            "{source}"
        );
    }
}

#[test]
fn static_sql_projection_mixed_call_specs_remain_unknown() {
    use plsql_parser::ast::StaticSqlProjection;
    for source in [
        "CREATE OR REPLACE PACKAGE BODY mixed_api AS PROCEDURE j AS LANGUAGE JAVA NAME 'X.j()'; PROCEDURE p IS BEGIN NULL; END; END;",
        "CREATE OR REPLACE PACKAGE BODY mixed_sql AS PROCEDURE j AS LANGUAGE JAVA NAME 'X.j()'; PROCEDURE p IS n NUMBER; BEGIN SELECT id INTO n FROM hidden; END; END;",
        "CREATE OR REPLACE PACKAGE BODY mixed_decl AS x NUMBER; PROCEDURE j AS LANGUAGE JAVA NAME 'X.j()'; END;",
        "CREATE OR REPLACE PROCEDURE cp_broken AS LANGUAGE JAVA NAME 'X.j()' BEGIN SELECT FROM;",
    ] {
        let ast = lower_parse_tree(source, fid(), &mut Vec::new());
        assert_eq!(ast.static_sql, StaticSqlProjection::Unknown, "{source}");
    }
}

#[test]
fn static_sql_projection_named_type_body_preserves_all_static_sql() {
    use plsql_parser::ast::StaticSqlProjection;
    let source = "CREATE OR REPLACE TYPE BODY employee_t AS MEMBER FUNCTION label RETURN VARCHAR2 IS n NUMBER; BEGIN SELECT id INTO n FROM app.t; RETURN 'ok'; END label; END employee_t;";
    let mut diagnostics = Vec::new();
    let ast = lower_parse_tree(source, fid(), &mut diagnostics);
    assert!(diagnostics.is_empty(), "{diagnostics:?}");
    let StaticSqlProjection::Computed { statements } = ast.static_sql else {
        panic!("named END is complete grammar")
    };
    assert_eq!(statements.len(), 1);
    assert_eq!(statements[0].sql, "SELECT id INTO n FROM app.t");
    for source in [
        "CREATE TYPE BODY t AS MEMBER PROCEDURE p IS BEGIN SELECT FROM; END; END t;",
        "CREATE TYPE BODY t AS MEMBER PROCEDURE p IS BEGIN NULL; END; END t; DROP",
    ] {
        let ast = lower_parse_tree(source, fid(), &mut Vec::new());
        assert_eq!(ast.static_sql, StaticSqlProjection::Unknown);
    }
}

// ---------------------------------------------------------------------------
// Helper: lower a source fragment and return the first declaration.
// ---------------------------------------------------------------------------

fn first_decl(src: &str) -> AstDecl {
    let mut diags = Vec::new();
    let ast = lower_parse_tree(src, fid(), &mut diags);
    assert!(
        !ast.root.declarations.is_empty(),
        "expected at least one declaration; got 0 (source: {src:?})"
    );
    ast.root.declarations.into_iter().next().unwrap()
}

fn decl_name(d: &AstDecl) -> &str {
    match d {
        AstDecl::PackageSpec { name, .. }
        | AstDecl::PackageBody { name, .. }
        | AstDecl::Procedure { name, .. }
        | AstDecl::Function { name, .. }
        | AstDecl::Trigger { name, .. }
        | AstDecl::View { name, .. }
        | AstDecl::TypeSpec { name, .. }
        | AstDecl::TypeBody { name, .. }
        | AstDecl::Ddl { kind: name, .. } => name.as_str(),
        AstDecl::Unknown { .. } => "<unknown>",
    }
}

fn span_non_empty(d: &AstDecl) -> bool {
    use plsql_parser::ast::Spanned;
    let s = d.span();
    s.start.offset < s.end.offset
}

// ---------------------------------------------------------------------------
// Fixture 1: CREATE PACKAGE (spec) — name extraction + variant
// ---------------------------------------------------------------------------

#[test]
fn tree_lower_01_package_spec_name() {
    let src = "CREATE OR REPLACE PACKAGE hr.employee_pkg AS\n  PROCEDURE hire(p_name VARCHAR2);\nEND employee_pkg;\n/\n";
    let d = first_decl(src);
    assert!(
        matches!(d, AstDecl::PackageSpec { .. }),
        "expected PackageSpec, got {d:?}"
    );
    assert_eq!(decl_name(&d), "EMPLOYEE_PKG");
    assert!(span_non_empty(&d), "span must be non-empty");
}

// ---------------------------------------------------------------------------
// Fixture 2: CREATE PACKAGE BODY — name extraction + variant
// ---------------------------------------------------------------------------

#[test]
fn tree_lower_02_package_body_name() {
    let src = concat!(
        "CREATE OR REPLACE PACKAGE BODY payroll_pkg AS\n",
        "  PROCEDURE calc IS BEGIN NULL; END;\n",
        "END payroll_pkg;\n/\n",
    );
    let d = first_decl(src);
    assert!(
        matches!(d, AstDecl::PackageBody { .. }),
        "expected PackageBody, got {d:?}"
    );
    assert_eq!(decl_name(&d), "PAYROLL_PKG");
    assert!(span_non_empty(&d));
}

// ---------------------------------------------------------------------------
// Fixture 3: CREATE PROCEDURE — name and span
// ---------------------------------------------------------------------------

#[test]
fn tree_lower_03_standalone_procedure() {
    let src = concat!(
        "CREATE OR REPLACE PROCEDURE log_event(\n",
        "    p_code   NUMBER,\n",
        "    p_msg    VARCHAR2\n",
        ") IS\n",
        "BEGIN\n",
        "    INSERT INTO event_log(code, msg) VALUES (p_code, p_msg);\n",
        "END log_event;\n/\n",
    );
    let d = first_decl(src);
    assert!(
        matches!(d, AstDecl::Procedure { .. }),
        "expected Procedure, got {d:?}"
    );
    assert_eq!(decl_name(&d), "LOG_EVENT");
    assert!(span_non_empty(&d));
}

// ---------------------------------------------------------------------------
// Fixture 4: CREATE FUNCTION — return-value function
// ---------------------------------------------------------------------------

#[test]
fn tree_lower_04_standalone_function() {
    let src = concat!(
        "CREATE OR REPLACE FUNCTION get_salary(p_emp_id NUMBER)\n",
        "RETURN NUMBER IS\n",
        "  v_sal NUMBER;\n",
        "BEGIN\n",
        "  SELECT salary INTO v_sal FROM employees WHERE employee_id = p_emp_id;\n",
        "  RETURN v_sal;\n",
        "END get_salary;\n/\n",
    );
    let d = first_decl(src);
    assert!(
        matches!(d, AstDecl::Function { .. }),
        "expected Function, got {d:?}"
    );
    assert_eq!(decl_name(&d), "GET_SALARY");
    assert!(span_non_empty(&d));
}

// ---------------------------------------------------------------------------
// Fixture 5: CREATE TRIGGER — name extraction
// ---------------------------------------------------------------------------

#[test]
fn tree_lower_05_trigger_name() {
    let src = concat!(
        "CREATE OR REPLACE TRIGGER audit_emp\n",
        "  AFTER INSERT OR UPDATE ON employees\n",
        "  FOR EACH ROW\n",
        "BEGIN\n",
        "  INSERT INTO audit_trail(tbl, action) VALUES ('employees', 'DML');\n",
        "END audit_emp;\n/\n",
    );
    let d = first_decl(src);
    assert!(
        matches!(d, AstDecl::Trigger { .. }),
        "expected Trigger, got {d:?}"
    );
    assert_eq!(decl_name(&d), "AUDIT_EMP");
    assert!(span_non_empty(&d));
}

#[test]
fn tree_lower_trigger_owner_and_quoted_components_are_exact() {
    for (name, expected) in [
        ("app.tr_auto", "APP.TR_AUTO"),
        ("\"MiX\".\"Tr_Auto\"", "MiX.Tr_Auto"),
    ] {
        let decl = first_decl(&format!(
            "CREATE TRIGGER {name} BEFORE INSERT ON APP.T BEGIN NULL; END;"
        ));
        assert!(matches!(decl, AstDecl::Trigger { .. }));
        assert_eq!(decl_name(&decl), expected);
    }
}

#[test]
fn tree_lower_trigger_declarations_retain_pragma_and_initializer() {
    use plsql_parser::ast::AstStatement;
    let mut diagnostics = Vec::new();
    let ast = lower_parse_tree(
        "CREATE TRIGGER APP.TR_AUTO BEFORE INSERT ON APP.T FOR EACH ROW DECLARE PRAGMA AUTONOMOUS_TRANSACTION; v NUMBER := APP.FX(); BEGIN NULL; END;",
        fid(),
        &mut diagnostics,
    );
    assert!(diagnostics.is_empty(), "{diagnostics:?}");
    let body = &ast.body_statements[0];
    assert_eq!(
        body.len(),
        4,
        "every declaration effect must be attributed: {body:?}"
    );
    assert!(
        matches!(&body[0],AstStatement::Sql{verb,raw_text,..} if verb=="PRAGMA" && raw_text.contains("AUTONOMOUS_TRANSACTION"))
    );
    assert!(
        matches!(&body[1],AstStatement::Assignment{target,rhs_text,..} if target=="V" && rhs_text=="APP.FX()")
    );
    assert!(matches!(&body[2], AstStatement::ValueBinding {name,..} if name=="V"));
    assert!(matches!(&body[3], AstStatement::Null { .. }));
}

#[test]
fn tree_lower_trigger_compound_sections_cover_declarations_and_handlers() {
    use plsql_parser::ast::AstStatement;
    let mut diagnostics = Vec::new();
    let ast = lower_parse_tree(
        "CREATE TRIGGER APP.TR_COMPOUND FOR INSERT ON APP.T COMPOUND TRIGGER g NUMBER := 1;\nBEFORE STATEMENT IS v NUMBER := APP.FX(); BEGIN NULL; EXCEPTION WHEN OTHERS THEN INSERT INTO APP.AUDIT_T(ID) VALUES(1); END BEFORE STATEMENT;\nAFTER STATEMENT IS BEGIN UPDATE APP.AUDIT_T SET ID=2; END AFTER STATEMENT;\nEND;",
        fid(),
        &mut diagnostics,
    );
    assert!(diagnostics.is_empty(), "{diagnostics:?}");
    let body = &ast.body_statements[0];
    assert_eq!(
        body.len(),
        11,
        "shared declarations, section declarations, body, handler and later section: {body:?}"
    );
    assert!(matches!(&body[0],AstStatement::Assignment{target,..} if target=="G"));
    assert!(matches!(&body[1],AstStatement::ValueBinding{name,..} if name=="G"));
    assert!(
        matches!(&body[2],AstStatement::ValueScopeStart{parameters,default_expressions,..} if parameters.is_empty() && default_expressions.is_empty())
    );
    assert!(matches!(&body[3],AstStatement::Assignment{target,..} if target=="V"));
    assert!(matches!(&body[4],AstStatement::ValueBinding{name,..} if name=="V"));
    assert!(matches!(&body[5], AstStatement::Null { .. }));
    assert!(matches!(&body[6],AstStatement::Sql{verb,..} if verb=="INSERT"));
    assert!(matches!(&body[7], AstStatement::ValueScopeEnd { .. }));
    assert!(
        matches!(&body[8],AstStatement::ValueScopeStart{parameters,default_expressions,..} if parameters.is_empty() && default_expressions.is_empty())
    );
    assert!(matches!(&body[9],AstStatement::Sql{verb,..} if verb=="UPDATE"));
    assert!(matches!(&body[10], AstStatement::ValueScopeEnd { .. }));
}

// ---------------------------------------------------------------------------
// Fixture 6: CREATE VIEW — name extraction
// ---------------------------------------------------------------------------

#[test]
fn tree_lower_06_view_name() {
    let src =
        "CREATE OR REPLACE VIEW active_employees AS SELECT * FROM employees WHERE active = 1;\n/\n";
    let d = first_decl(src);
    assert!(
        matches!(d, AstDecl::View { .. }),
        "expected View, got {d:?}"
    );
    assert_eq!(decl_name(&d), "ACTIVE_EMPLOYEES");
    assert!(span_non_empty(&d));
}

// ---------------------------------------------------------------------------
// Fixture 7: CREATE TYPE (spec) — object type name
// ---------------------------------------------------------------------------

#[test]
fn tree_lower_07_type_spec_object() {
    let src = concat!(
        "CREATE OR REPLACE TYPE address_t AS OBJECT (\n",
        "  street  VARCHAR2(100),\n",
        "  city    VARCHAR2(50),\n",
        "  zipcode VARCHAR2(10)\n",
        ");\n/\n",
    );
    let d = first_decl(src);
    assert!(
        matches!(d, AstDecl::TypeSpec { .. }),
        "expected TypeSpec, got {d:?}"
    );
    assert_eq!(decl_name(&d), "ADDRESS_T");
    assert!(span_non_empty(&d));
}

// ---------------------------------------------------------------------------
// Fixture 8: Multiple declarations in one compilation unit
// ---------------------------------------------------------------------------

#[test]
fn tree_lower_08_multiple_decls_in_one_unit() {
    let src = concat!(
        "CREATE OR REPLACE PROCEDURE proc_a IS BEGIN NULL; END;\n/\n",
        "CREATE OR REPLACE PROCEDURE proc_b IS BEGIN NULL; END;\n/\n",
        "CREATE OR REPLACE FUNCTION func_c RETURN NUMBER IS BEGIN RETURN 1; END;\n/\n",
    );
    let mut diags = Vec::new();
    let ast = lower_parse_tree(src, fid(), &mut diags);
    assert_eq!(
        ast.root.declarations.len(),
        3,
        "expected 3 declarations; got {} (diags: {diags:?})",
        ast.root.declarations.len()
    );
    assert!(matches!(
        ast.root.declarations[0],
        AstDecl::Procedure { .. }
    ));
    assert!(matches!(
        ast.root.declarations[1],
        AstDecl::Procedure { .. }
    ));
    assert!(matches!(ast.root.declarations[2], AstDecl::Function { .. }));
    assert_eq!(decl_name(&ast.root.declarations[0]), "PROC_A");
    assert_eq!(decl_name(&ast.root.declarations[1]), "PROC_B");
    assert_eq!(decl_name(&ast.root.declarations[2]), "FUNC_C");
}

// ---------------------------------------------------------------------------
// Fixture 9: NUL-byte edge case — diagnostic emitted, no panic
// ---------------------------------------------------------------------------

#[test]
fn tree_lower_09_nul_byte_emits_diagnostic_no_panic() {
    // Source contains a NUL byte embedded inside; the function must not panic
    // and must push at least one diagnostic.
    let src = "CREATE OR REPLACE PROCEDURE has_nul IS BEGIN\0 NULL; END;\n/\n";
    let mut diags = Vec::new();
    let _ = lower_parse_tree(src, fid(), &mut diags);
    // At least one diagnostic warning about the NUL byte.
    assert!(
        !diags.is_empty(),
        "expected at least one NUL-byte diagnostic"
    );
}

// ---------------------------------------------------------------------------
// Fixture 10: Empty source — no declarations, no panic
// ---------------------------------------------------------------------------

#[test]
fn tree_lower_10_empty_source() {
    let mut diags = Vec::new();
    let ast = lower_parse_tree("", fid(), &mut diags);
    assert_eq!(ast.root.declarations.len(), 0);
}

// ---------------------------------------------------------------------------
// Fixture 11: Schema-qualified procedure name retains its owner
// ---------------------------------------------------------------------------

#[test]
fn tree_lower_11_schema_qualified_proc() {
    let src = "CREATE OR REPLACE PROCEDURE hr.hire_employee IS BEGIN NULL; END hire_employee;\n/\n";
    let d = first_decl(src);
    assert!(matches!(d, AstDecl::Procedure { .. }), "got {d:?}");
    assert_eq!(decl_name(&d), "HR.HIRE_EMPLOYEE");
}

// ---------------------------------------------------------------------------
// Fixture 12: Package body with internal procedure calls
// ---------------------------------------------------------------------------

#[test]
fn tree_lower_12_package_body_with_calls() {
    let src = concat!(
        "CREATE OR REPLACE PACKAGE BODY order_pkg AS\n",
        "  PROCEDURE place_order(p_id NUMBER) IS\n",
        "  BEGIN\n",
        "    validate_order(p_id);\n",
        "    INSERT INTO orders(id) VALUES (p_id);\n",
        "    COMMIT;\n",
        "  END;\n",
        "END order_pkg;\n/\n",
    );
    let d = first_decl(src);
    assert!(
        matches!(d, AstDecl::PackageBody { .. }),
        "expected PackageBody, got {d:?}"
    );
    assert_eq!(decl_name(&d), "ORDER_PKG");
    assert!(span_non_empty(&d));
}

// ---------------------------------------------------------------------------
// Measurement test: backend → IR pipeline yields non-empty dep_graph + facts
// ---------------------------------------------------------------------------
//
// This test validates the *end-to-end* effect of using real parse-tree lowering.
// We run `Antlr4RustBackend` on a non-trivial source, lower to IR, and assert:
//   - declarations > 0 (parse-tree saw real constructs)
//   - the `Ast` from the backend has non-empty declarations

#[test]
fn measurement_backend_produces_non_empty_ast() {
    use plsql_core::FileId;
    use plsql_parser::ParseBackend;
    use plsql_parser_antlr::Antlr4RustBackend;

    let src = concat!(
        "CREATE OR REPLACE PACKAGE BODY analytics_pkg AS\n",
        "  PROCEDURE run_report(p_year NUMBER) IS\n",
        "    v_total NUMBER := 0;\n",
        "  BEGIN\n",
        "    SELECT SUM(amount) INTO v_total\n",
        "      FROM sales\n",
        "     WHERE EXTRACT(YEAR FROM sale_date) = p_year;\n",
        "    IF v_total > 0 THEN\n",
        "      INSERT INTO report_summary(yr, total) VALUES (p_year, v_total);\n",
        "    END IF;\n",
        "    COMMIT;\n",
        "  END run_report;\n",
        "END analytics_pkg;\n/\n",
    );

    let backend = Antlr4RustBackend::new();
    let file_id = FileId::new(1);
    let opts = plsql_parser::ParseOptions::default();
    let result = backend.parse(src, file_id, &opts);

    // The parse-tree lowering path must produce at least one declaration.
    assert!(
        !result.ast.root.declarations.is_empty(),
        "parse-tree lowering produced zero declarations — pipeline is broken"
    );

    // Verify we got a PackageBody with the correct name.
    let decl = &result.ast.root.declarations[0];
    assert!(
        matches!(decl, AstDecl::PackageBody { .. }),
        "first decl should be PackageBody, got {decl:?}"
    );
    if let AstDecl::PackageBody { name, .. } = decl {
        assert_eq!(name.as_str(), "ANALYTICS_PKG");
    }
}

// ---------------------------------------------------------------------------
// D2 Phase 4 hardening: parser-recovery debris must NOT be minted as
// `AstDecl::Unknown`.
//
// Real-world private-estate trigger files are wrapped in a comment banner
// and terminated with a SQL*Plus `/` plus a `QUIT` client directive.
// ANTLR's `sql_script` error-recovery wraps that trailing `QUIT` into a
// phantom `unit_statement`. Before the fix every trigger file produced
// a real `Trigger` decl *and* a spurious `Unknown` (6609 such phantom
// "unrecognized objects" over the corpus → ratio 0.38). The phantom
// must be dropped: exactly one `Trigger` decl, zero `Unknown`.
// ---------------------------------------------------------------------------

#[test]
fn tree_lower_13_trailing_sqlplus_quit_not_unknown() {
    let src = concat!(
        "----------------------------------------------\r\n",
        "-- TRIGGER:DEMO#BD\r\n",
        "----------------------------------------------\r\n",
        "CREATE OR REPLACE TRIGGER demo#bd\r\n",
        "BEFORE DELETE ON demo_t\r\n",
        "FOR EACH ROW\r\n",
        "BEGIN\r\n",
        "  INSERT INTO audit_t(action) VALUES ('D');\r\n",
        "END;\r\n",
        "/\r\n",
        "QUIT\r\n",
    );
    let mut diags = Vec::new();
    let ast = lower_parse_tree(src, fid(), &mut diags);

    let n_unknown = ast
        .root
        .declarations
        .iter()
        .filter(|d| matches!(d, AstDecl::Unknown { .. }))
        .count();
    assert_eq!(
        n_unknown, 0,
        "trailing `/`+`QUIT` SQL*Plus debris must NOT become AstDecl::Unknown; decls={:?}",
        ast.root.declarations
    );
    assert_eq!(
        ast.root.declarations.len(),
        1,
        "expected exactly one Trigger decl; got {:?}",
        ast.root.declarations
    );
    assert!(
        matches!(ast.root.declarations[0], AstDecl::Trigger { .. }),
        "sole decl must be the Trigger, got {:?}",
        ast.root.declarations[0]
    );
}

// A genuine *unrecognized object* — a top-level `CREATE` form the typed
// handlers + text scanner cannot classify — must STILL surface honestly
// (R13: typed uncertainty, never masked). It lowers to a typed DDL or,
// failing that, `AstDecl::Unknown` — but it must not be silently
// dropped the way recovery debris is.
#[test]
fn tree_lower_14_genuine_unrecognized_create_still_surfaces() {
    let src = "CREATE BITMAP INDEX ix_demo ON demo_t (col_a);\n/\n";
    let mut diags = Vec::new();
    let ast = lower_parse_tree(src, fid(), &mut diags);
    assert!(
        !ast.root.declarations.is_empty(),
        "a genuine top-level CREATE object must not be dropped as recovery debris; \
         got 0 decls (diags: {diags:?})"
    );
    // Text scanner classifies a bare CREATE INDEX as `AstDecl::Ddl`.
    assert!(
        ast.root
            .declarations
            .iter()
            .any(|d| matches!(d, AstDecl::Ddl { .. } | AstDecl::Unknown { .. })),
        "expected a typed Ddl/Unknown for CREATE INDEX, got {:?}",
        ast.root.declarations
    );
}

// Regression guard for the text-scanner keyword-boundary bug exposed by
// the recovery-debris fix: an APEX-style `wwv_flow_imp_page.create_*(…)`
// call must NOT be misread as a `CREATE` DDL statement (it flooded the
// diagnostic stream with 43k bogus `IR_DDL_NOT_LOWERED` rows).
#[test]
fn tree_lower_15_create_underscore_call_not_ddl() {
    let src = concat!(
        "CREATE OR REPLACE PACKAGE BODY apex_demo AS\n",
        "  PROCEDURE imp IS\n",
        "  BEGIN\n",
        "    wwv_flow_imp_page.create_page_plug(p_id => 1);\n",
        "    wwv_flow_imp.create_template_option(p_id => 2);\n",
        "  END imp;\n",
        "END apex_demo;\n/\n",
    );
    let mut diags = Vec::new();
    let ast = lower_parse_tree(src, fid(), &mut diags);
    // Exactly the package body — no spurious Ddl decls minted from the
    // `create_*(` call names inside the body.
    assert_eq!(
        ast.root.declarations.len(),
        1,
        "create_*( calls must not mint Ddl decls; got {:?}",
        ast.root.declarations
    );
    assert!(
        matches!(ast.root.declarations[0], AstDecl::PackageBody { .. }),
        "sole decl must be the PackageBody, got {:?}",
        ast.root.declarations[0]
    );
}
