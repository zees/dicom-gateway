use super::log::parse_size;
use super::validate::is_valid_uid;
use super::*;
use std::path::PathBuf;

fn parse(toml: &str) -> Config {
    toml::from_str(toml).expect("TOML parse failed")
}

// ── Pipelines (plan 33) ──────────────────────────────────────────────────

/// Validate `entries` with `{dir}` standing for a folder that holds
/// `hooks.rhai`; "" when valid.
fn pipeline_error(entries: &str) -> String {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("hooks.rhai"), "fn on_stored(ctx, ds) {}").unwrap();
    let text = entries.replace("{dir}", &dir.path().display().to_string().replace('\\', "/"));
    match validate(&parse(&format!("[frontend]
mode = \"dimse\"
[archive]
dir = \"archive\"
{text}"))) {
        Ok(()) => String::new(),
        Err(e) => e.to_string(),
    }
}

#[test]
fn a_pipeline_parses_with_its_params() {
    let cfg = parse(
        r#"
            [[frontend.scp.pipelines]]
            ae_title = "ADD-ATTRS"
            script = "hooks.rhai"
            [frontend.scp.pipelines.params]
            suffix = " [GW]"
            limit = 3
            "#,
    );
    let p = &cfg.frontend.scp.pipelines[0];
    assert_eq!(p.script, PathBuf::from("hooks.rhai"));
    assert!(p.files.is_none());
    assert_eq!(p.params.get("suffix").and_then(|v| v.as_str()), Some(" [GW]"));
    assert_eq!(p.params.get("limit").and_then(|v| v.as_integer()), Some(3));
    assert!(ScpConfig::default().pipelines.is_empty());
}

#[test]
fn a_valid_pipeline_set_is_accepted() {
    let err = pipeline_error(
        r#"
            [[frontend.scp.pipelines]]
            ae_title = "ONE"
            script = "{dir}/hooks.rhai"
            files = "{dir}"
            [[frontend.scp.pipelines]]
            ae_title = "TWO"
            script = "{dir}/hooks.rhai"
            "#,
    );
    assert_eq!(err, "");
}

#[test]
fn impossible_pipelines_are_refused() {
    for (entries, expected) in [
        ("ae_title = \"DICOM-GATEWAY\"
script = \"{dir}/hooks.rhai\"", "must differ"),
        ("ae_title = \"WAY-TOO-LONG-AE-TITLE\"
script = \"{dir}/hooks.rhai\"", "1 to 16"),
        ("ae_title = \"P\"
script = \"{dir}/missing.rhai\"", "is not a file"),
        ("ae_title = \"P\"
script = \"{dir}/hooks.rhai\"
files = \"{dir}/missing\"", "not a folder"),
    ] {
        let err = pipeline_error(&format!("[[frontend.scp.pipelines]]
{entries}"));
        assert!(err.contains(expected), "{entries}: {err}");
    }
    let twice = "[[frontend.scp.pipelines]]
ae_title = \"P\"
script = \"{dir}/hooks.rhai\"
";
    assert!(pipeline_error(&twice.repeat(2)).contains("more than one"));
    let err = validate(&parse(
        "[frontend]
mode = \"dicom_web\"
[frontend.dicomweb]
bind_addr = \"0.0.0.0:8080\"
             [[frontend.scp.pipelines]]
ae_title = \"P\"
script = \"hooks.rhai\"",
    ))
    .unwrap_err()
    .to_string();
    assert!(err.contains("needs the DIMSE SCP"), "{err}");
}

#[test]
fn pipeline_paths_are_relative_to_the_config_file() {
    let mut cfg = parse(
        "[[frontend.scp.pipelines]]
ae_title = \"P\"
script = \"pipelines/a.rhai\"
files = \"pipelines/files\"",
    );
    resolve_paths(&mut cfg, Path::new("/srv/gw/config.toml"));
    let p = &cfg.frontend.scp.pipelines[0];
    assert_eq!(p.script, Path::new("/srv/gw").join("pipelines/a.rhai"));
    assert_eq!(p.files.as_deref(), Some(Path::new("/srv/gw").join("pipelines/files").as_path()));
}

// ── Service switches ──────────────────────────────────────────────────────

#[test]
fn every_service_is_on_unless_disabled() {
    let cfg = parse(
        r#"
            [frontend]
            mode = "both"
            [frontend.scp]
            disabled_services = ["c_get", "c_store"]
            [frontend.dicomweb]
            disabled_services = ["send_rs"]
            "#,
    );
    let scp = &cfg.frontend.scp;
    assert!(!scp.service_enabled(DimseService::CGet));
    assert!(!scp.service_enabled(DimseService::CStore));
    assert!(scp.service_enabled(DimseService::CFind));
    let dw = cfg.frontend.dicomweb.as_ref().unwrap();
    assert!(!dw.service_enabled(DicomWebService::SendRs));
    assert!(dw.service_enabled(DicomWebService::Stow));
}

/// A typo must not leave the service it meant to switch off running.
#[test]
fn an_unknown_service_is_refused_at_parse_time() {
    let err = toml::from_str::<Config>(
        r#"
            [frontend.scp]
            disabled_services = ["c_gte"]
            "#,
    )
    .expect_err("refused");
    assert!(err.to_string().contains("c_gte"), "{err}");
}

#[test]
fn an_empty_scp_host_is_refused() {
    let cfg = parse(
        r#"
            [frontend]
            mode = "dimse"
            [frontend.scp]
            host = ""
            [backend]
            mode = "archive"
            [archive]
            dir = "a"
            "#,
    );
    let err = validate(&cfg).unwrap_err().to_string();
    assert!(err.contains("[frontend.scp] host is empty"), "{err}");
}

/// Both frontends on one port: whichever binds second gets EADDRINUSE, so
/// the symptom is a missing listener rather than an obviously wrong number.
#[test]
fn two_listeners_on_one_port_are_refused() {
    let cfg = parse(
        r#"
            [frontend]
            mode = "both"
            [frontend.scp]
            host = "127.0.0.1"
            port = 8080
            [frontend.dicomweb]
            bind_addr = "127.0.0.1:8080"
            [backend]
            mode = "archive"
            [archive]
            dir = "a"
            "#,
    );
    let err = validate(&cfg).unwrap_err().to_string();
    assert!(err.contains("both listen on port 8080"), "{err}");
}

/// A wildcard covers every address on its port, so it collides with a
/// listener named for one of them.
#[test]
fn a_wildcard_collides_with_a_named_address_on_its_port() {
    let cfg = parse(
        r#"
            [frontend]
            mode = "both"
            [frontend.scp]
            host = "0.0.0.0"
            port = 8080
            [frontend.dicomweb]
            bind_addr = "127.0.0.1:8080"
            [backend]
            mode = "archive"
            [archive]
            dir = "a"
            "#,
    );
    let err = validate(&cfg).unwrap_err().to_string();
    assert!(err.contains("both listen on port 8080"), "{err}");
}

/// The admin listener starts before the frontends, so its port is taken
/// from under them — a mistyped admin port stops the whole instance.
#[test]
fn the_admin_ui_may_not_take_a_frontend_port() {
    let cfg = parse(
        r#"
            [frontend]
            mode = "dicom_web"
            [frontend.dicomweb]
            bind_addr = "127.0.0.1:8080"
            [backend]
            mode = "archive"
            [archive]
            dir = "a"
            [admin]
            enabled = true
            bind_addr = "127.0.0.1:8080"
            "#,
    );
    let err = validate(&cfg).unwrap_err().to_string();
    assert!(err.contains("[admin] bind_addr"), "{err}");
}

/// Different ports on one host, which is the ordinary arrangement.
#[test]
fn listeners_on_different_ports_are_fine() {
    let cfg = parse(
        r#"
            [frontend]
            mode = "both"
            [frontend.scp]
            host = "0.0.0.0"
            port = 11112
            [frontend.dicomweb]
            bind_addr = "0.0.0.0:8080"
            [backend]
            mode = "archive"
            [archive]
            dir = "a"
            [admin]
            enabled = true
            bind_addr = "127.0.0.1:8443"
            "#,
    );
    assert!(validate(&cfg).is_ok(), "{:?}", validate(&cfg));
}

#[test]
fn c_move_retrieval_without_a_move_aet_is_refused() {
    let cfg = parse(
        r#"
            [frontend]
            mode = "dicom_web"
            [frontend.dicomweb]
            bind_addr = "0.0.0.0:8080"
            [backend]
            mode = "dimse"
            [dimse_client]
            host = "pacs"
            port = 104
            calling_ae_title = "GW"
            called_ae_title = "PACS"
            retrieve_method = "c_move"
            "#,
    );
    let err = validate(&cfg).unwrap_err().to_string();
    assert!(err.contains("requires move_aet"), "{err}");
}

/// The same refusal reached the other way: C-GET switched off leaves
/// C-MOVE, which needs the listener all the same. The complaint has to say
/// so, because the operator never chose C-MOVE.
#[test]
fn a_disabled_c_get_inherits_the_c_move_requirements() {
    let cfg = parse(
        r#"
            [frontend]
            mode = "dicom_web"
            [frontend.dicomweb]
            bind_addr = "0.0.0.0:8080"
            [backend]
            mode = "dimse"
            [dimse_client]
            host = "pacs"
            port = 104
            calling_ae_title = "GW"
            called_ae_title = "PACS"
            disabled_services = ["c_get"]
            "#,
    );
    let err = validate(&cfg).unwrap_err().to_string();
    assert!(err.contains("c_get is disabled"), "{err}");
    assert!(err.contains("requires move_aet"), "{err}");
}

#[test]
fn c_move_retrieval_without_a_port_anywhere_is_refused() {
    let base = r#"
            [frontend]
            mode = "dicom_web"
            [frontend.dicomweb]
            bind_addr = "0.0.0.0:8080"
            [backend]
            mode = "dimse"
            [dimse_client]
            host = "pacs"
            port = 104
            calling_ae_title = "GW"
            called_ae_title = "PACS"
            retrieve_method = "c_move"
            move_aet = "GWMOVE"
        "#;
    let err = validate(&parse(base)).unwrap_err().to_string();
    assert!(err.contains("requires move_port"), "{err}");

    // Either way of supplying it is enough.
    let with_port = parse(&format!("{base}
move_port = 11113
"));
    assert!(validate(&with_port).is_ok(), "{:?}", validate(&with_port));
    let ret_convention = parse(&base.replace(r#""GWMOVE""#, r#""RET11113""#));
    assert!(validate(&ret_convention).is_ok(), "{:?}", validate(&ret_convention));
}

/// The bind address the gateway would only complain about at startup —
/// by which time the editor that wrote it is gone and the listener with it.
#[test]
fn an_empty_dicomweb_bind_addr_is_refused() {
    let cfg = parse(
        r#"
            [frontend]
            mode = "dicom_web"
            [frontend.dicomweb]
            bind_addr = ""
            [backend]
            mode = "archive"
            [archive]
            dir = "a"
            "#,
    );
    let err = validate(&cfg).unwrap_err().to_string();
    assert!(err.contains("bind_addr is empty"), "{err}");
}

#[test]
fn a_malformed_dicomweb_bind_addr_is_refused() {
    let mut cfg = parse(
        r#"
            [frontend]
            mode = "dicom_web"
            [frontend.dicomweb]
            bind_addr = "8080"
            [backend]
            mode = "archive"
            [archive]
            dir = "a"
            "#,
    );
    let err = validate(&cfg).unwrap_err().to_string();
    assert!(err.contains("address:port"), "{err}");

    // Not serving HTTP at all, a stale section is not worth refusing over.
    cfg.frontend.mode = FrontendMode::Dimse;
    assert!(validate(&cfg).is_ok(), "{:?}", validate(&cfg));
}

#[test]
fn a_good_dicomweb_bind_addr_parses_to_what_the_server_binds() {
    let cfg = parse(
        r#"
            [frontend.dicomweb]
            bind_addr = "0.0.0.0:8080"
            "#,
    );
    let addr = cfg.frontend.dicomweb.unwrap().socket_addr().expect("parses");
    assert_eq!(addr.port(), 8080);
}

#[test]
fn an_scp_without_any_service_is_refused() {
    let mut cfg = parse(
        r#"
            [frontend]
            mode = "dimse"
            [backend]
            mode = "archive"
            [archive]
            dir = "a"
            "#,
    );
    cfg.frontend.scp.disabled_services = DimseService::ALL.to_vec();
    let err = validate(&cfg).unwrap_err().to_string();
    assert!(err.contains("every DIMSE service"), "{err}");
    // Not running the SCP at all, the list does not matter.
    cfg.frontend.mode = FrontendMode::DicomWeb;
    cfg.frontend.dicomweb = parse("[frontend.dicomweb]").frontend.dicomweb;
    assert!(validate(&cfg).is_ok());
}

#[test]
fn send_rs_is_not_a_backend_service() {
    let cfg = parse(
        r#"
            [frontend]
            mode = "dimse"
            [backend]
            mode = "dicom_web"
            [dicomweb]
            base_url = "http://pacs"
            disabled_services = ["send_rs"]
            "#,
    );
    let err = validate(&cfg).unwrap_err().to_string();
    assert!(err.contains("frontend service"), "{err}");
}

#[test]
fn a_retrieve_uses_the_other_method_while_the_configured_one_is_off() {
    let cfg = |method: &str, disabled: &str| {
        parse(&format!(
            r#"
                [dimse_client]
                host = "pacs"
                port = 104
                calling_ae_title = "GW"
                called_ae_title = "PACS"
                retrieve_method = "{method}"
                disabled_services = [{disabled}]
                "#
        ))
        .dimse_client
        .unwrap()
    };
    assert_eq!(cfg("c_get", "").effective_retrieve_method(), Some(RetrieveMethod::CGet));
    assert_eq!(cfg("c_get", r#""c_get""#).effective_retrieve_method(), Some(RetrieveMethod::CMove));
    assert_eq!(cfg("c_move", r#""c_move""#).effective_retrieve_method(), Some(RetrieveMethod::CGet));
    assert_eq!(cfg("c_get", r#""c_get", "c_move""#).effective_retrieve_method(), None);
}

// ── Admin UI ──────────────────────────────────────────────────────────────

#[test]
fn admin_ui_is_off_and_loopback_by_default() {
    let cfg = parse("");
    assert!(!cfg.admin.enabled);
    assert_eq!(cfg.admin.bind_addr, "127.0.0.1:8443");
    assert!(cfg.admin.socket_addr().unwrap().ip().is_loopback());
    // A disabled UI refuses nothing; there is nothing to refuse.
    assert!(cfg.admin.listen_refusal().is_none());
}

#[test]
fn a_file_still_setting_the_removed_allow_restart_loads() {
    // `[admin] allow_restart` was declared but never read (plan 49).
    let cfg = parse("[admin]\nenabled = true\nallow_restart = false\n");
    assert!(cfg.admin.enabled);
}

#[test]
fn a_disabled_admin_ui_offers_no_link() {
    assert_eq!(parse("").admin.browse_url(), None);
}

#[test]
fn a_wildcard_bind_is_offered_as_a_loopback_link() {
    // The regression this guards: offering `http://0.0.0.0:8443` to the
    // desktop, which browsers either refuse or resolve unpredictably.
    let v4 = parse(
        r#"
            [admin]
            enabled = true
            bind_addr = "0.0.0.0:8443"
            "#,
    );
    assert_eq!(v4.admin.browse_url().as_deref(), Some("http://127.0.0.1:8443/"));

    let v6 = parse(
        r#"
            [admin]
            enabled = true
            bind_addr = "[::]:8443"
            "#,
    );
    assert_eq!(v6.admin.browse_url().as_deref(), Some("http://[::1]:8443/"));
}

#[test]
fn a_concrete_bind_is_offered_verbatim_and_follows_the_scheme() {
    let plain = parse(
        r#"
            [admin]
            enabled = true
            bind_addr = "127.0.0.1:9000"
            "#,
    );
    assert_eq!(plain.admin.browse_url().as_deref(), Some("http://127.0.0.1:9000/"));

    // With TLS material the link must say https, or the operator meets the
    // raw TLS alert bytes in the browser instead of a login page.
    let dir = tempfile::tempdir().expect("tempdir");
    let cert = dir.path().join("admin.pem");
    let key = dir.path().join("admin.key");
    std::fs::write(&cert, "x").expect("cert");
    std::fs::write(&key, "x").expect("key");
    let secure = parse(&format!(
        r#"
            [admin]
            enabled = true
            bind_addr = "10.0.0.5:8443"
            tls_cert = '{}'
            tls_key = '{}'
            [[admin.users]]
            name = "ops"
            password_hash = "$argon2id$v=19$m=1,t=1,p=1$c2FsdA$hash"
            "#,
        cert.display(),
        key.display()
    ));
    assert_eq!(secure.admin.browse_url().as_deref(), Some("https://10.0.0.5:8443/"));
}

#[test]
fn a_malformed_bind_addr_offers_no_link_rather_than_a_broken_one() {
    let cfg = parse(
        r#"
            [admin]
            enabled = true
            bind_addr = "not-an-address"
            "#,
    );
    assert_eq!(cfg.admin.browse_url(), None);
}

#[test]
fn admin_ui_on_loopback_needs_no_tls_or_accounts() {
    let cfg = parse(
        r#"
            [admin]
            enabled = true
            bind_addr = "127.0.0.1:9000"
            "#,
    );
    assert!(cfg.admin.listen_refusal().is_none());
}

#[test]
fn admin_ui_off_loopback_is_refused_without_tls() {
    let cfg = parse(
        r#"
            # Frontend TLS is present and must not count: the admin listener
            # needs material of its own before it may leave loopback.
            [frontend]
            tls_cert = "frontend.pem"
            tls_key  = "frontend-key.pem"

            [admin]
            enabled = true
            bind_addr = "0.0.0.0:9000"
            "#,
    );
    let reason = cfg.admin.listen_refusal().expect("must refuse");
    assert!(reason.contains("requires TLS"), "{reason}");
}

#[test]
fn admin_ui_off_loopback_is_refused_without_an_account() {
    let cfg = parse(
        r#"
            [admin]
            enabled = true
            bind_addr = "192.168.1.10:9000"
            tls_cert = "admin.pem"
            tls_key  = "admin-key.pem"
            "#,
    );
    let reason = cfg.admin.listen_refusal().expect("must refuse");
    assert!(reason.contains("[[admin.users]]"), "{reason}");
}

/// The opt-out waives the account, not TLS: a test network gets a UI
/// without a login, but still not a plain-HTTP one.
#[test]
fn admin_ui_off_loopback_may_waive_the_account_but_not_tls() {
    let without_tls = parse(
        r#"
            [admin]
            enabled = true
            bind_addr = "0.0.0.0:9000"
            allow_network_without_login = true
            "#,
    );
    let reason = without_tls.admin.listen_refusal().expect("must refuse");
    assert!(reason.contains("requires TLS"), "{reason}");

    let with_tls = parse(
        r#"
            [admin]
            enabled = true
            bind_addr = "0.0.0.0:9000"
            tls_cert = "admin.pem"
            tls_key  = "admin-key.pem"
            allow_network_without_login = true
            "#,
    );
    assert!(with_tls.admin.listen_refusal().is_none());
}

/// Each waiver lifts only its own requirement: without TLS but with the
/// account requirement still in force, the listener is still refused.
#[test]
fn admin_ui_off_loopback_may_waive_tls_independently_of_the_account() {
    let tls_only = parse(
        r#"
            [admin]
            enabled = true
            bind_addr = "0.0.0.0:9000"
            allow_network_without_tls = true
            "#,
    );
    let reason = tls_only.admin.listen_refusal().expect("must refuse");
    assert!(reason.contains("[[admin.users]]"), "{reason}");

    let both = parse(
        r#"
            [admin]
            enabled = true
            bind_addr = "0.0.0.0:9000"
            allow_network_without_tls = true
            allow_network_without_login = true
            "#,
    );
    assert!(both.admin.listen_refusal().is_none());
    assert_eq!(both.admin.scheme(), "http");
}

/// With TLS and an account, a network-reachable admin port is allowed:
/// both gates the payload needs are in place.
#[test]
fn admin_ui_off_loopback_is_allowed_with_tls_and_an_account() {
    let cfg = parse(
        r#"
            [admin]
            enabled = true
            bind_addr = "192.168.1.10:9000"
            tls_cert = "admin.pem"
            tls_key  = "admin-key.pem"

            [[admin.users]]
            name = "operator"
            password_hash = "$argon2id$v=19$m=19456,t=2,p=1$c2FsdA$aGFzaA"
            "#,
    );
    assert!(cfg.admin.listen_refusal().is_none());
}

/// Enabling the UI on an instance that already has frontend TLS must not
/// turn the admin port into HTTPS behind the operator's back: a browser
/// sent to `http://` on a TLS listener gets a TLS alert, which renders as
/// line noise rather than as any kind of diagnosis.
#[test]
fn admin_ui_does_not_inherit_the_frontend_certificate() {
    let cfg = parse(
        r#"
            [frontend]
            tls_cert = "frontend.pem"
            tls_key  = "frontend-key.pem"

            [admin]
            enabled = true
            "#,
    );
    assert!(cfg.admin.tls_material().is_none());
    assert_eq!(cfg.admin.scheme(), "http");

    let own = parse(
        r#"
            [frontend]
            tls_cert = "frontend.pem"
            tls_key  = "frontend-key.pem"

            [admin]
            enabled = true
            tls_cert = "admin.pem"
            tls_key  = "admin-key.pem"
            "#,
    );
    let (cert, key) = own.admin.tls_material().expect("its own pair");
    assert_eq!(cert, Path::new("admin.pem"));
    assert_eq!(key, Path::new("admin-key.pem"));
    assert_eq!(own.admin.scheme(), "https");
}

/// A half-configured pair is not TLS: one path without the other must not
/// silently produce a plaintext listener the operator believes is secured.
#[test]
fn admin_tls_needs_both_halves() {
    let cfg = parse(
        r#"
            [admin]
            enabled = true
            tls_cert = "admin.pem"
            "#,
    );
    assert!(cfg.admin.tls_material().is_none());
    assert_eq!(cfg.admin.scheme(), "http");
}

#[test]
fn admin_certificate_is_anchored_at_the_config_file() {
    let mut cfg = parse(
        r#"
            [admin]
            enabled = true
            tls_cert = "certs/admin.pem"
            tls_key  = "certs/admin-key.pem"
            "#,
    );
    resolve_paths(&mut cfg, Path::new("/srv/gateways/archive.toml"));
    assert_eq!(
        cfg.admin.tls_cert.as_deref(),
        Some(Path::new("/srv/gateways/certs/admin.pem"))
    );
    assert_eq!(
        cfg.admin.tls_key.as_deref(),
        Some(Path::new("/srv/gateways/certs/admin-key.pem"))
    );
}

#[test]
fn a_malformed_admin_bind_addr_refuses_the_listener_not_the_gateway() {
    let cfg = parse(
        r#"
            [admin]
            enabled = true
            bind_addr = "not-an-address"
            "#,
    );
    // `validate` says nothing about it: DICOM service must not depend on
    // the UI being configured correctly.
    let complaint = validate(&cfg).err().map(|e| e.to_string()).unwrap_or_default();
    assert!(!complaint.contains("admin"), "{complaint}");
    assert!(!complaint.contains("bind_addr"), "{complaint}");
    let reason = cfg.admin.listen_refusal().expect("must refuse");
    assert!(reason.contains("bind_addr"), "{reason}");
}

// ── Log rotation limits ───────────────────────────────────────────────────

#[test]
fn log_sizes_parse_as_text_or_bytes() {
    assert_eq!(parse_size("10MB").unwrap(), 10 * 1024 * 1024);
    assert_eq!(parse_size(" 512 kb ").unwrap(), 512 * 1024);
    assert_eq!(parse_size("2GiB").unwrap(), 2 * 1024 * 1024 * 1024);
    assert_eq!(parse_size("4096").unwrap(), 4096);
    assert_eq!(parse_size("0").unwrap(), 0);

    assert!(parse_size("10 furlongs").is_err());
    assert!(parse_size("MB").is_err());
    assert!(parse_size("99999999999999999999GB").is_err());

    let cfg = parse(
        r#"
            [log]
            max_file_size = 4096
        "#,
    );
    assert_eq!(cfg.log.max_file_size, 4096);
}

/// An upgraded config that predates these keys must come up bounded, not
/// unlimited — that is the whole point of the defaults.
#[test]
fn omitted_rotation_keys_fall_back_to_bounded_defaults() {
    let cfg = parse(
        r#"
            [log]
            file = true
        "#,
    );
    assert_eq!(cfg.log.max_file_size, 10 * 1024 * 1024);
    assert_eq!(cfg.log.retain_days, 30);
    assert_eq!(cfg.log.max_files, 100);

    // Same story when `[log]` is absent altogether and `Default` supplies
    // the section.
    let cfg = parse("[frontend]\n");
    assert_eq!(cfg.log.max_file_size, 10 * 1024 * 1024);
    assert_eq!(cfg.log.retain_days, 30);
}

// ── Concurrency limits ────────────────────────────────────────────────────

#[test]
fn per_peer_association_cap_defaults_to_elastic() {
    // A fixed fraction would penalise the ordinary case of one client
    // working alone — exactly the case that should run fastest.
    let scp = parse("[frontend.scp]
max_associations = 200
").frontend.scp;
    assert_eq!(scp.peer_cap(), PeerCap::Elastic { total: 200 });
}

#[test]
fn per_peer_association_cap_is_explicitly_settable_and_disablable() {
    let scp = parse("[frontend.scp]
max_associations_per_peer = 3
").frontend.scp;
    assert_eq!(scp.peer_cap(), PeerCap::Fixed(3));

    let scp = parse("[frontend.scp]
max_associations_per_peer = 0
").frontend.scp;
    assert_eq!(scp.peer_cap(), PeerCap::Unlimited, "0 opts out of the per-peer cap");
}

#[test]
fn scp_shutdown_wait_limit_defaults_to_fifteen_minutes_and_can_be_switched_off() {
    let scp = parse("[frontend.scp]\n").frontend.scp;
    assert_eq!(scp.shutdown_wait_limit(), Some(std::time::Duration::from_secs(900)));

    let scp = parse("[frontend.scp]\nshutdown_wait_limit_secs = 60\n").frontend.scp;
    assert_eq!(scp.shutdown_wait_limit(), Some(std::time::Duration::from_secs(60)));

    let scp = parse("[frontend.scp]\nshutdown_wait_limit = false\nshutdown_wait_limit_secs = 60\n").frontend.scp;
    assert_eq!(scp.shutdown_wait_limit(), None, "off: wait as long as they last");

    let scp = parse("[frontend.scp]\nshutdown_wait_limit_secs = 0\n").frontend.scp;
    assert_eq!(scp.shutdown_wait_limit(), Some(std::time::Duration::ZERO), "0 closes at once");
}

#[test]
fn a_shutdown_wait_limit_over_a_day_is_refused() {
    let check = |extra: &str| {
        validate(&parse(&format!(
            "[frontend.scp]\n{extra}\n[backend]\nmode = \"archive\"\n[archive]\ndir = \"a\"\n"
        )))
    };
    for secs in [0u64, 900, 86_399, 86_400] {
        check(&format!("shutdown_wait_limit_secs = {secs}")).unwrap();
    }
    for secs in [86_401, i64::MAX as u64] {
        let err = check(&format!("shutdown_wait_limit_secs = {secs}")).unwrap_err().to_string();
        assert!(err.contains(&secs.to_string()) && err.contains("shutdown_wait_limit = false"), "{err}");
    }
}

/// The shipped example states both keys at their defaults, so the
/// choice is visible to whoever edits it.
#[test]
fn the_example_config_shows_the_shutdown_wait_limit_at_its_default() {
    let text = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/config.toml")).unwrap();
    assert!(text.lines().any(|l| l.trim() == "shutdown_wait_limit = true"), "config.toml must set shutdown_wait_limit");
    assert!(text.lines().any(|l| l.trim() == "shutdown_wait_limit_secs = 900"), "config.toml must set shutdown_wait_limit_secs");
    let shipped = parse(&text).frontend.scp;
    let default = ScpConfig::default();
    assert_eq!(shipped.shutdown_wait_limit(), default.shutdown_wait_limit());
}

#[test]
fn scp_idle_timeout_defaults_on_and_zero_disables_it() {
    let scp = parse("[frontend.scp]
").frontend.scp;
    assert_eq!(scp.idle_timeout(), Some(std::time::Duration::from_secs(300)));

    let scp = parse("[frontend.scp]
idle_timeout_secs = 0
").frontend.scp;
    assert_eq!(scp.idle_timeout(), None);
}

#[test]
fn dicomweb_request_limits_default_to_an_elastic_per_client_share() {
    let cfg = parse(
        "[frontend.dicomweb]
bind_addr = \"0.0.0.0:8080\"
max_concurrent_requests = 100
",
    );
    let fe = cfg.frontend.dicomweb.unwrap();
    assert_eq!(fe.request_limit(), Some(100));
    assert_eq!(fe.per_client_cap(), Some(PeerCap::Elastic { total: 100 }));
}

#[test]
fn disabling_the_global_request_cap_disables_the_per_client_one() {
    // A per-client cap without a global cap bounds nothing once enough
    // distinct clients connect, so it must not survive on its own.
    let cfg = parse(
        "[frontend.dicomweb]
bind_addr = \"0.0.0.0:8080\"
             max_concurrent_requests = 0
max_concurrent_requests_per_client = 5
",
    );
    let fe = cfg.frontend.dicomweb.unwrap();
    assert_eq!(fe.request_limit(), None);
    assert_eq!(fe.per_client_cap(), None);
}

#[test]
fn dicomweb_request_caps_default_when_the_section_omits_them() {
    let cfg = parse("[frontend.dicomweb]
bind_addr = \"0.0.0.0:8080\"
");
    let fe = cfg.frontend.dicomweb.unwrap();
    assert_eq!(fe.max_concurrent_requests, 100);
    assert_eq!(fe.per_client_cap(), Some(PeerCap::Elastic { total: 100 }));
}

#[test]
fn private_sop_class_keys_default_off_and_their_uids_are_checked() {
    let cfg = parse("");
    assert!(cfg.frontend.scp.extra_sop_classes.is_empty());
    assert!(!cfg.frontend.scp.accept_unknown_sop_classes);

    let cfg = parse("[frontend.scp]
extra_sop_classes = [\"1.2.826.0.1.3680043.2.1234.5.1\"]
accept_unknown_sop_classes = true
");
    assert_eq!(cfg.frontend.scp.extra_sop_classes, ["1.2.826.0.1.3680043.2.1234.5.1"]);
    assert!(cfg.frontend.scp.accept_unknown_sop_classes);

    assert!(is_valid_uid("1.2.826.0.1.3680043.2.1234.5.1"));
    for bad in ["", "1..2", ".1.2", "1.2.", "1.2.x", "1.2 3", "1".repeat(65).as_str()] {
        assert!(!is_valid_uid(bad), "{bad:?}");
    }
}

#[test]
fn cmove_associations_default_to_five_and_a_destination_overrides_them() {
    let cfg = parse("[[move_destinations]]
ae_title = \"WS\"
host = \"h\"
port = 104
");
    assert_eq!(cfg.frontend.scp.cmove_associations, 5);
    assert_eq!(cfg.move_destinations[0].max_associations, None);
    assert_eq!(cmove_associations(&cfg.frontend.scp, &cfg.move_destinations[0]), 5);

    let cfg = parse("[frontend.scp]
cmove_associations = 3

[[move_destinations]]
ae_title = \"WS\"
host = \"h\"
port = 104
max_associations = 8

[[move_destinations]]
ae_title = \"OTHER\"
host = \"h\"
port = 105
");
    assert_eq!(cmove_associations(&cfg.frontend.scp, &cfg.move_destinations[0]), 8);
    assert_eq!(cmove_associations(&cfg.frontend.scp, &cfg.move_destinations[1]), 3);
}

#[test]
fn zero_cmove_associations_behave_as_one() {
    let cfg = parse("[frontend.scp]
cmove_associations = 0

[[move_destinations]]
ae_title = \"WS\"
host = \"h\"
port = 104

[[move_destinations]]
ae_title = \"OTHER\"
host = \"h\"
port = 105
max_associations = 0
");
    assert_eq!(cmove_associations(&cfg.frontend.scp, &cfg.move_destinations[0]), 1);
    assert_eq!(cmove_associations(&cfg.frontend.scp, &cfg.move_destinations[1]), 1);
}

#[test]
fn backend_acquire_timeouts_default_on_and_zero_waits_forever() {
    // 0 restores the pre-timeout behaviour (wait indefinitely) rather than
    // meaning "fail immediately", which would break every busy gateway.
    let cfg = parse("[dimse_client]
host = \"p\"
port = 104
                         calling_ae_title = \"A\"
called_ae_title = \"B\"
");
    let dc = cfg.dimse_client.unwrap();
    assert_eq!(dc.acquire_timeout(), Some(std::time::Duration::from_secs(300)));
    // The same default as `frontend.scp.max_pdu_length`: what the gateway
    // accepts as an SCP is what it asks for as an SCU.
    assert_eq!(dc.max_pdu_length, 262_144);

    let cfg = parse("[dimse_client]
host = \"p\"
port = 104
                         calling_ae_title = \"A\"
called_ae_title = \"B\"
                         max_pdu_length = 32762
");
    assert_eq!(cfg.dimse_client.unwrap().max_pdu_length, 32_762);

    let cfg = parse("[dimse_client]
host = \"p\"
port = 104
                         calling_ae_title = \"A\"
called_ae_title = \"B\"
                         acquire_timeout_secs = 0
");
    assert_eq!(cfg.dimse_client.unwrap().acquire_timeout(), None);

    let cfg = parse("[dicomweb]
base_url = \"http://x/dicomweb\"
acquire_timeout_secs = 45
");
    assert_eq!(
        cfg.dicomweb.unwrap().acquire_timeout(),
        Some(std::time::Duration::from_secs(45))
    );
}

// ── Instance path resolution ──────────────────────────────────────────────

#[test]
fn relative_paths_anchor_at_the_config_directory() {
    // The bug this guards: under systemd the working directory is `/`, and
    // under the Windows SCM it is System32 — neither has any relation to
    // the deployment folder the operator installed from.
    let mut cfg = parse(
        r#"
            [archive]
            dir = "./dicom-archive"
            [log]
            file = true
        "#,
    );
    resolve_paths(&mut cfg, Path::new("/srv/gateways/archive.toml"));

    assert_eq!(
        cfg.archive.as_ref().unwrap().dir,
        PathBuf::from("/srv/gateways/./dicom-archive")
    );
    assert_eq!(cfg.log.dir, Some(PathBuf::from("/srv/gateways/logs")));
}

#[test]
fn absolute_paths_are_left_alone() {
    let mut cfg = parse(
        r#"
            [archive]
            dir = "/var/lib/dicom/archive"
            [log]
            dir = "/var/log/dicom"
        "#,
    );
    resolve_paths(&mut cfg, Path::new("/srv/gateways/archive.toml"));

    assert_eq!(
        cfg.archive.as_ref().unwrap().dir,
        PathBuf::from("/var/lib/dicom/archive")
    );
    assert_eq!(cfg.log.dir, Some(PathBuf::from("/var/log/dicom")));
}

#[test]
fn a_bare_config_name_keeps_todays_cwd_relative_behaviour() {
    // `dicom-gateway --config config.toml run` from the deployment folder
    // must resolve exactly as it did before this change.
    let mut cfg = parse("[archive]\ndir = \"./dicom-archive\"\n");
    resolve_paths(&mut cfg, Path::new("config.toml"));

    assert_eq!(
        cfg.archive.as_ref().unwrap().dir,
        PathBuf::from("./dicom-archive")
    );
    assert_eq!(cfg.log.dir, Some(PathBuf::from("./logs")));
}

#[test]
fn audit_repository_defaults_to_a_per_instance_db() {
    let mut cfg = parse("[atna.repository]\n");
    resolve_paths(&mut cfg, Path::new("/srv/gateways/archive.toml"));
    let repo = cfg.audit_repository().expect("enabled by default");
    assert_eq!(repo.db.as_deref(), Some(Path::new("/srv/gateways/audit/archive.db")));
    assert_eq!(repo.max_message, 65536);
    assert_eq!(repo.retain_days, 2190);
}

#[test]
fn audit_repository_db_is_anchored_at_the_config() {
    let mut cfg = parse("[atna.repository]\ndb = \"logs/audit.db\"\n");
    resolve_paths(&mut cfg, Path::new("/srv/gateways/archive.toml"));
    assert_eq!(
        cfg.audit_repository().and_then(|r| r.db.as_deref()),
        Some(Path::new("/srv/gateways/logs/audit.db"))
    );
}

#[test]
fn audit_repository_off_unless_configured_or_enabled() {
    assert!(parse("").audit_repository().is_none());
    assert!(parse("[atna.repository]\nenabled = false\n").audit_repository().is_none());
}

#[test]
fn audit_repository_max_message_below_rfc_5425_minimum_fails_validate() {
    let err = validate(&parse("[atna.repository]\nmax_message = 100\n")).unwrap_err().to_string();
    assert!(err.contains("max_message"), "{err}");
}

#[test]
fn audit_sender_defaults_and_anchoring() {
    let mut cfg = parse("[atna.audit]\nhost = \"arr\"\ntls_ca_cert = \"pki/arr.pem\"\n");
    resolve_paths(&mut cfg, Path::new("/srv/gateways/archive.toml"));
    let sender = cfg.audit_sender().expect("enabled by default");
    assert_eq!((sender.transport, sender.port()), (AuditTransport::Tls, 6514));
    assert_eq!(sender.spool_dir.as_deref(), Some(Path::new("/srv/gateways/audit/archive-spool")));
    assert_eq!(sender.tls_ca_cert.as_deref(), Some(Path::new("/srv/gateways/pki/arr.pem")));
    assert_eq!(parse("[atna.audit]\nhost = \"arr\"\ntransport = \"udp\"\n").audit_sender().unwrap().port(), 514);
    assert!(parse("[atna.audit]\nenabled = false\n").audit_sender().is_none());
}

#[test]
fn audit_sender_needs_a_host_and_a_whole_client_identity() {
    let err = validate(&parse("[atna.audit]\n")).unwrap_err().to_string();
    assert!(err.contains("host"), "{err}");
    let err = validate(&parse("[atna.audit]\nhost = \"arr\"\ntls_client_cert = \"a.pem\"\n")).unwrap_err().to_string();
    assert!(err.contains("tls_client_key"), "{err}");
    let unused = validate(&parse("[atna.audit]\nenabled = false\n")).err().map(|e| e.to_string());
    assert!(!unused.is_some_and(|e| e.contains("atna")), "an unused section is not checked");
}

// ── Audit receiver (plan 44 part B) ─────────────────────────────────────

#[test]
fn ip_networks_match_their_addresses() {
    let net: IpNetwork = "10.20.0.0/16".parse().unwrap();
    assert!(net.contains("10.20.3.4".parse().unwrap()));
    assert!(!net.contains("10.21.0.1".parse().unwrap()));
    assert!(net.contains("::ffff:10.20.0.9".parse().unwrap()), "an IPv4-mapped address is its IPv4 address");
    assert!(!net.contains("fd00::1".parse().unwrap()));
    let one: IpNetwork = "192.0.2.7".parse().unwrap();
    assert!(one.contains("192.0.2.7".parse().unwrap()) && !one.contains("192.0.2.8".parse().unwrap()));
    let v6: IpNetwork = "fd00::/8".parse().unwrap();
    assert!(v6.contains("fd12::1".parse().unwrap()));
    let all: IpNetwork = "0.0.0.0/0".parse().unwrap();
    assert!(all.contains("203.0.113.1".parse().unwrap()));
    for bad in ["10.0.0.0/33", "host/8", "10.0.0.0/x"] {
        assert!(bad.parse::<IpNetwork>().is_err(), "{bad}");
    }
}

#[test]
fn the_audit_receiver_is_checked() {
    let err = |text: &str| validate(&parse(text)).unwrap_err().to_string();
    assert!(err("[atna.repository]\nlisten_tls = \"6514\"\n").contains("listen_tls"));
    assert!(err("[atna.repository]\nlisten_udp = \"0.0.0.0:514\"\nallowed_networks = [\"10/8\"]\n").contains("allowed_networks"));
    let e = err("[atna.repository]\nlisten_tls = \"0.0.0.0:6514\"\n");
    assert!(e.contains("tls_cert"), "{e}");

    let dir = tempfile::tempdir().unwrap();
    let (cert, key) = tls_material(dir.path());
    let tls = format!("[frontend]\ntls_cert = '{}'\ntls_key = '{}'\n", cert.display(), key.display());
    let e = err(&format!("{tls}[archive]\ndir = 'a'\n[atna.repository]\nlisten_tls = \"0.0.0.0:6514\"\n"));
    assert!(e.contains("tls_client_ca"), "{e}");
    let ok = format!("{tls}tls_client_ca = '{}'\n[archive]\ndir = 'a'\n[atna.repository]\nlisten_tls = \"0.0.0.0:6514\"\n", cert.display());
    validate(&parse(&ok)).expect("a TLS receiver with the frontend's certificate and client CA");

    // Forwarding into its own listener.
    let e = err(&format!("{ok}[atna.audit]\nhost = \"localhost\"\ntls_ca_cert = 'ca.pem'\n"));
    assert!(e.contains("forwarded to themselves"), "{e}");
    validate(&parse(&format!("{ok}[atna.audit]\nhost = \"arr.example.org\"\n"))).expect("another ARR");
    validate(&parse(&format!("{ok}[atna.audit]\nhost = \"localhost\"\nport = 6515\n"))).expect("another port");
}

#[test]
fn strict_mode_refuses_the_udp_receiver() {
    let cfg = parse("[atna]\nenforce = true\n[atna.repository]\nlisten_udp = \"0.0.0.0:514\"\n");
    assert!(atna_refusals(&cfg).iter().any(|r| r.contains("listen_udp")));
}

/// Every PHI-carrying connection of this gateway, mutually authenticated.
const STRICT: &str = r#"
[frontend]
mode = "both"
tls_cert = "gw.pem"
tls_key = "gw.key"
tls_client_ca = "ca.pem"
tls_client_auth_dimse = "required"
tls_client_auth_dicomweb = "required"
[frontend.dicomweb]
bind_addr = "0.0.0.0:443"
[backend]
mode = "archive"
[archive]
dir = "archive"
[[move_destinations]]
ae_title = "WS1"
host = "ws1"
port = 104
tls_server_name = "ws1"
tls_client_cert = "gw.pem"
tls_client_key = "gw.key"
[atna]
enforce = true
[atna.audit]
host = "arr"
tls_ca_cert = "arr-ca.pem"
"#;

#[test]
fn a_fully_mutual_tls_configuration_meets_strict_mode() {
    assert_eq!(atna_refusals(&parse(STRICT)), Vec::<String>::new());
}

#[test]
fn strict_mode_names_every_connection_that_is_not_mutual_tls() {
    let lax = STRICT
        .replace("tls_client_auth_dimse = \"required\"", "tls_client_auth_dimse = \"optional\"")
        .replace("tls_server_name = \"ws1\"\n", "")
        .replace("tls_ca_cert = \"arr-ca.pem\"", "transport = \"udp\"");
    let refusals = atna_refusals(&parse(&lax));
    assert_eq!(refusals.len(), 3, "{refusals:#?}");
    for key in ["tls_client_auth_dimse", "WS1 has no TLS", "udp"] {
        assert!(refusals.iter().any(|r| r.contains(key)), "{key} missing from {refusals:#?}");
    }
    let err = validate(&parse(&lax)).unwrap_err().to_string();
    assert!(err.contains("ITI-19") && err.contains("tls_client_auth_dimse"), "{err}");
}

#[test]
fn strict_mode_covers_the_backends_admin_and_browser() {
    let cfg = parse(
        "[frontend]\nmode = \"dicom_web\"\n[backend]\nmode = \"dicom_web\"\n\
             [dicomweb]\nbase_url = \"http://pacs/dicomweb\"\n\
             [admin]\nenabled = true\nbind_addr = \"0.0.0.0:8443\"\n[atna]\nenforce = true\n",
    );
    let refusals = atna_refusals(&cfg).join("\n");
    for key in ["base_url is not https", "[dicomweb] has no client certificate", "[admin] tls_cert", "require_client_cert"] {
        assert!(refusals.contains(key), "{key} missing from\n{refusals}");
    }
    let browser = parse("[archive]\ndir = \"a\"\nbrowser = true\nbrowser_bind_addr = \"0.0.0.0:8090\"\n");
    assert!(atna_refusals(&browser).iter().any(|r| r.contains("archive browser")));
}

/// The strict-mode examples of the manual (`doc/manual/05_tls.md`, "A
/// complete example") pass `validate` under `enforce`: the archive one
/// as printed, the gateway one with its backend section in place of the
/// archive's and one frontend.
#[test]
fn the_manuals_strict_mode_examples_pass() {
    let page = include_str!("../../doc/manual/05_tls.md").replace("\r\n", "\n");
    let section = &page[page.find("### A complete example").expect("the section")..];
    let blocks: Vec<&str> = section
        .split("```toml\n")
        .skip(1)
        .take(2)
        .map(|b| &b[..b.find("```").expect("a closed block")])
        .collect();
    // The certificates and keys the examples name, under pki/.
    let dir = tempfile::tempdir().unwrap();
    let pki = dir.path().join("pki");
    std::fs::create_dir(&pki).unwrap();
    for (cert, key) in [("gateway.pem", "gateway.key"), ("admin.pem", "admin.key"), ("site-ca.pem", "site-ca.key"), ("operators-ca.pem", "operators-ca.key")] {
        let made = tempfile::tempdir().unwrap();
        let (c, k) = tls_material(made.path());
        std::fs::copy(c, pki.join(cert)).unwrap();
        std::fs::copy(k, pki.join(key)).unwrap();
    }
    let config_path = dir.path().join("gateway.toml");
    let load = |text: &str| {
        let mut cfg = parse(text);
        resolve_paths(&mut cfg, &config_path);
        cfg
    };

    let archive = load(blocks[0]);
    assert!(archive.atna.enforce);
    assert_eq!(atna_refusals(&archive), Vec::<String>::new());
    validate(&archive).expect("the archive example");

    let gateway = blocks[0]
        .replace("mode                     = \"both\"", "mode                     = \"dicom_web\"")
        .replace("[backend]\nmode = \"archive\"\n\n[archive]\ndir = \"archive\"\n", blocks[1]);
    let gateway = load(&gateway);
    assert_eq!(gateway.backend.mode, BackendMode::DicomWeb);
    assert_eq!(atna_refusals(&gateway), Vec::<String>::new());
    validate(&gateway).expect("the gateway example");
}

#[test]
fn without_enforce_nothing_new_is_refused() {
    let lax = STRICT.replace("enforce = true", "enforce = false").replace("tls_ca_cert = \"arr-ca.pem\"", "transport = \"udp\"");
    let err = validate(&parse(&lax)).err().map(|e| e.to_string()).unwrap_or_default();
    assert!(!err.contains("ITI-19"), "{err}");
}

/// Strict mode needs no TLS version rule because no mode goes below
/// TLS 1.2 (BCP 195). A mode that did would have to add one.
#[test]
fn every_tls_version_mode_meets_the_tls_1_2_floor() {
    for mode in [FrontendTlsVersionMode::Tls13, FrontendTlsVersionMode::Tls13WithFallback12, FrontendTlsVersionMode::Tls12] {
        for v in mode.protocol_versions() {
            assert!(
                matches!(v.version, rustls::ProtocolVersion::TLSv1_2 | rustls::ProtocolVersion::TLSv1_3),
                "{} allows {:?}",
                mode.as_str(),
                v.version
            );
        }
    }
}

#[test]
fn instance_name_is_the_config_stem() {
    assert_eq!(instance_name(Path::new("/srv/gw/archive.toml")), "archive");
    assert_eq!(instance_name(Path::new("gateway.toml")), "gateway");
    assert_eq!(instance_name(Path::new("/")), "dicom-gateway");
}

#[test]
fn omitted_log_section_still_gets_working_defaults() {
    // `#[serde(default)]` on the field would otherwise hand back a derived
    // `Default` that ignores the per-field serde defaults, leaving the log
    // level empty and the ring buffer off.
    let cfg = parse("");
    assert_eq!(cfg.log.level, "info");
    assert!(cfg.log.ring_buffer);
    assert!(cfg.observe.enabled);
    assert!(!cfg.observe.allow_control);
}

// ── Defaults ──────────────────────────────────────────────────────────────

#[test]
fn empty_toml_parses_to_defaults() {
    let cfg = parse("");
    assert_eq!(cfg.frontend.mode, FrontendMode::Dimse);
    assert_eq!(cfg.backend.mode, BackendMode::Archive);
    assert_eq!(cfg.frontend.scp.ae_title, "DICOM-GATEWAY");
    assert_eq!(cfg.frontend.scp.port, 11112);
    assert_eq!(cfg.frontend.scp.max_pdu_length, 262_144);
    assert_eq!(cfg.frontend.scp.max_associations, 10);
    assert!(cfg.dicomweb.is_none());
    assert!(cfg.archive.is_none());
    assert!(cfg.dimse_client.is_none());
}

#[test]
fn default_config_fails_validate_missing_archive() {
    // Default: backend.mode = archive but no [archive] section.
    assert!(validate(&parse("")).is_err());
}

// ── backend.mode = "archive" ──────────────────────────────────────────────

#[test]
fn dimse_frontend_archive_backend_validates_ok() {
    let cfg = parse(
        r#"
            [archive]
            dir = "/tmp/dicom"
            "#,
    );
    assert!(validate(&cfg).is_ok());
}

#[test]
fn archive_changes_defaults_to_on_with_a_bounded_window() {
    let cfg = parse(
        r#"
            [archive]
            dir = "/tmp/dicom"
            "#,
    );
    let arc = cfg.archive.as_ref().unwrap();
    assert!(arc.changes, "the feed is on by default where the archive runs");
    assert_eq!(arc.changes_retain, 100_000, "retention is bounded by default");
}

#[test]
fn archive_changes_can_be_disabled_and_made_unbounded() {
    let cfg = parse(
        r#"
            [archive]
            dir = "/tmp/dicom"
            changes = false
            changes_retain = 0
            "#,
    );
    let arc = cfg.archive.as_ref().unwrap();
    assert!(!arc.changes);
    assert_eq!(arc.changes_retain, 0);
}

#[test]
fn archive_allow_delete_defaults_to_true() {
    let cfg = parse(
        r#"
            [archive]
            dir = "/tmp/dicom"
            "#,
    );
    assert!(cfg.archive.as_ref().unwrap().allow_delete);

    let cfg = parse(
        r#"
            [archive]
            dir = "/tmp/dicom"
            allow_delete = false
            "#,
    );
    assert!(!cfg.archive.as_ref().unwrap().allow_delete);
}

// ── backend.mode = "dicom_web" ─────────────────────────────────────────────

#[test]
fn dimse_frontend_dicomweb_backend_validates_ok() {
    let cfg = parse(
        r#"
            [backend]
            mode = "dicom_web"
            [dicomweb]
            base_url = "http://localhost:8080"
            "#,
    );
    assert_eq!(cfg.backend.mode, BackendMode::DicomWeb);
    assert!(validate(&cfg).is_ok());
}

#[test]
fn dicomweb_backend_without_section_fails_validate() {
    let cfg = parse(
        r#"
            [backend]
            mode = "dicom_web"
            "#,
    );
    assert!(validate(&cfg).is_err());
}

// ── frontend.mode = "both" ────────────────────────────────────────────────

#[test]
fn both_mode_without_archive_fails_validate() {
    let cfg = parse(
        r#"
            [frontend]
            mode = "both"
            [frontend.dicomweb]
            "#,
    );
    assert!(validate(&cfg).is_err());
}

#[test]
fn both_mode_with_archive_and_dicomweb_validates_ok() {
    let cfg = parse(
        r#"
            [frontend]
            mode = "both"
            [frontend.dicomweb]
            [backend]
            mode = "archive"
            [archive]
            dir = "/tmp/dicom"
            "#,
    );
    assert!(validate(&cfg).is_ok());
}

#[test]
fn both_mode_with_non_archive_backend_fails_validate() {
    let cfg = parse(
        r#"
            [frontend]
            mode = "both"
            [frontend.dicomweb]
            [backend]
            mode = "dicom_web"
            [dicomweb]
            base_url = "http://localhost:8080"
            "#,
    );
    assert!(validate(&cfg).is_err());
}

// ── frontend.mode = "dicom_web" ────────────────────────────────────────────

#[test]
fn dicomweb_frontend_without_dicomweb_section_fails_validate() {
    let cfg = parse(
        r#"
            [frontend]
            mode = "dicom_web"
            [backend]
            mode = "archive"
            [archive]
            dir = "/tmp/dicom"
            "#,
    );
    assert!(validate(&cfg).is_err());
}

// ── DICOMweb → DICOMweb (plan 30) ─────────────────────────────────────────

fn relay_config(base_url: &str, frontend: &str) -> Config {
    parse(&format!(
        r#"
            [frontend]
            mode = "dicom_web"
            [frontend.dicomweb]
            {frontend}
            [backend]
            mode = "dicom_web"
            [dicomweb]
            base_url = "{base_url}"
            "#
    ))
}

#[test]
fn a_dicomweb_frontend_takes_a_dicomweb_backend_without_dimse_client() {
    let cfg = relay_config("https://pacs.example.org/dicomweb", "");
    validate(&cfg).unwrap();
    let mut no_section = cfg.clone();
    no_section.dicomweb = None;
    let err = validate(&no_section).unwrap_err().to_string();
    assert!(err.contains("[dicomweb]"), "{err}");
}

#[test]
fn a_dicomweb_backend_pointing_at_its_own_listener_is_refused() {
    for url in [
        "http://127.0.0.1:8080/dicomweb",
        "http://localhost:8080/dicomweb/",
        "http://[::1]:8080/dicomweb/studies",
        "http://0.0.0.0:8080/dicomweb",
    ] {
        let err = validate(&relay_config(url, "")).unwrap_err().to_string();
        assert!(err.contains("own DICOMweb listener"), "{url}: {err}");
    }
    let bound = relay_config("http://10.1.2.3:9000/dicomweb", r#"bind_addr = "10.1.2.3:9000""#);
    assert!(validate(&bound).is_err(), "the bound address is local too");
    let public = relay_config(
        "https://Gateway.example.org/dicomweb/",
        r#"public_url = "https://gateway.example.org/dicomweb""#,
    );
    let err = validate(&public).unwrap_err().to_string();
    assert!(err.contains("public_url"), "{err}");
}

#[test]
fn another_port_or_path_on_the_same_host_is_another_server() {
    for url in [
        "http://127.0.0.1:8081/dicomweb",
        "http://localhost:8042/dicom-web",
        "http://localhost:8080/other",
        "http://localhost/dicomweb",
        "https://pacs.example.org:8080/dicomweb",
    ] {
        validate(&relay_config(url, "")).unwrap_or_else(|e| panic!("{url}: {e}"));
    }
    let public = relay_config(
        "https://pacs.example.org/dicomweb",
        r#"public_url = "https://gateway.example.org/dicomweb""#,
    );
    validate(&public).unwrap();
}

#[test]
fn retrieve_cache_keys_are_shared_by_both_backends() {
    let cfg = parse(
        r#"
            [dimse_client]
            host = "pacs"
            port = 104
            calling_ae_title = "GW"
            called_ae_title = "PACS"
            retrieve_cache_max_bytes = 1000
            [dicomweb]
            base_url = "http://pacs"
            retrieve_cache = false
            retrieve_cache_idle_secs = 5
            "#,
    );
    let dimse = &cfg.dimse_client.unwrap().cache;
    assert!(dimse.retrieve_cache);
    assert_eq!((dimse.retrieve_cache_max_bytes, dimse.retrieve_cache_idle_secs), (1000, 600));
    let dicomweb = &cfg.dicomweb.unwrap().cache;
    assert!(!dicomweb.retrieve_cache);
    assert_eq!((dicomweb.retrieve_cache_idle_secs, dicomweb.retrieve_cache_max_age_secs), (5, 3600));
}

// ── Invalid TOML ──────────────────────────────────────────────────────────

#[test]
fn invalid_frontend_mode_string_returns_parse_error() {
    assert!(toml::from_str::<Config>(r#"[frontend]
mode = "foobar""#).is_err());
}

#[test]
fn invalid_backend_mode_string_returns_parse_error() {
    assert!(toml::from_str::<Config>(r#"[backend]
mode = "foobar""#).is_err());
}

// ── DicomWebConfig TLS inference ──────────────────────────────────────────

#[test]
fn dicomweb_config_https_url_implies_tls() {
    let cfg = DicomWebConfig {
        base_url: "https://server.example.com/wado".to_string(),
        use_tls: None,
        tls_server_name: None,
        tls_ca_cert: None,
        tls_client_cert: None,
        tls_client_key: None,
        auth_token: None,
        parallel_retrieve_threshold: None,
        max_parallel_connections: 20,
        acquire_timeout_secs: 300,
        disabled_services: Vec::new(),
        encoding: Default::default(),
        cache: crate::config::RetrieveCacheConfig::off(),
    };
    assert!(cfg.use_tls_enabled());
}

#[test]
fn dicomweb_config_http_url_does_not_imply_tls() {
    let cfg = DicomWebConfig {
        base_url: "http://server.example.com/wado".to_string(),
        use_tls: None,
        tls_server_name: None,
        tls_ca_cert: None,
        tls_client_cert: None,
        tls_client_key: None,
        auth_token: None,
        parallel_retrieve_threshold: None,
        max_parallel_connections: 20,
        acquire_timeout_secs: 300,
        disabled_services: Vec::new(),
        encoding: Default::default(),
        cache: crate::config::RetrieveCacheConfig::off(),
    };
    assert!(!cfg.use_tls_enabled());
}

#[test]
fn dicomweb_config_use_tls_true_overrides_http_url() {
    let cfg = DicomWebConfig {
        base_url: "http://server.example.com".to_string(),
        use_tls: Some(true),
        tls_server_name: None,
        tls_ca_cert: None,
        tls_client_cert: None,
        tls_client_key: None,
        auth_token: None,
        parallel_retrieve_threshold: None,
        max_parallel_connections: 20,
        acquire_timeout_secs: 300,
        disabled_services: Vec::new(),
        encoding: Default::default(),
        cache: crate::config::RetrieveCacheConfig::off(),
    };
    assert!(cfg.use_tls_enabled());
}

// ── Frontend client-certificate authentication (mTLS) ─────────────────────

#[test]
fn client_auth_defaults_to_off() {
    let cfg = parse("");
    assert_eq!(cfg.frontend.tls_client_auth_dimse, FrontendClientAuthMode::Off);
    assert_eq!(cfg.frontend.tls_client_auth_dicomweb, FrontendClientAuthMode::Off);
    assert!(cfg.frontend.tls_client_ca.is_none());
}

#[test]
fn client_auth_modes_parse() {
    let cfg = parse(
        r#"
            [frontend]
            tls_client_auth_dimse = "required"
            tls_client_auth_dicomweb = "optional"
            tls_client_ca = "/pki/clients-ca.pem"
            "#,
    );
    assert_eq!(cfg.frontend.tls_client_auth_dimse, FrontendClientAuthMode::Required);
    assert_eq!(cfg.frontend.tls_client_auth_dicomweb, FrontendClientAuthMode::Optional);
    assert!(cfg.frontend.tls_client_auth_dimse.enabled());
    assert!(!FrontendClientAuthMode::Off.enabled());
}

#[test]
fn client_auth_without_client_ca_fails_validate() {
    let cfg = parse(
        r#"
            [frontend]
            tls_cert = "/pki/server.pem"
            tls_key = "/pki/server.key"
            tls_client_auth_dimse = "required"
            [archive]
            dir = "/tmp/dicom"
            "#,
    );
    let err = validate(&cfg).unwrap_err().to_string();
    assert!(err.contains("tls_client_ca"), "{err}");
}

#[test]
fn client_auth_without_tls_material_fails_validate() {
    let cfg = parse(
        r#"
            [frontend]
            tls_client_ca = "/pki/clients-ca.pem"
            tls_client_auth_dimse = "required"
            [archive]
            dir = "/tmp/dicom"
            "#,
    );
    let err = validate(&cfg).unwrap_err().to_string();
    assert!(err.contains("tls_cert"), "{err}");
}

#[test]
fn client_auth_with_listener_tls_disabled_fails_validate() {
    let cfg = parse(
        r#"
            [frontend]
            tls_cert = "/pki/server.pem"
            tls_key = "/pki/server.key"
            tls_dimse_enabled = false
            tls_client_ca = "/pki/clients-ca.pem"
            tls_client_auth_dimse = "required"
            [archive]
            dir = "/tmp/dicom"
            "#,
    );
    let err = validate(&cfg).unwrap_err().to_string();
    assert!(err.contains("requires TLS to be enabled"), "{err}");
}

/// A real certificate and key on disk. The material checks read what a
/// listener would, so a fictional path no longer stands in for one.
fn tls_material(dir: &Path) -> (PathBuf, PathBuf) {
    let signing_key = rcgen::KeyPair::generate().expect("a key");
    let cert = rcgen::CertificateParams::new(vec!["localhost".to_string()])
        .expect("parameters")
        .self_signed(&signing_key)
        .expect("a certificate");
    let cert_path = dir.join("server.pem");
    let key_path = dir.join("server.key");
    std::fs::write(&cert_path, cert.pem()).unwrap();
    std::fs::write(&key_path, signing_key.serialize_pem()).unwrap();
    (cert_path, key_path)
}

#[test]
fn client_auth_fully_configured_validates_ok() {
    let dir = tempfile::tempdir().unwrap();
    let (cert, key) = tls_material(dir.path());
    let cfg = parse(&format!(
        r#"
            [frontend]
            tls_cert = '{cert}'
            tls_key = '{key}'
            tls_client_ca = '{cert}'
            tls_client_auth_dimse = "required"
            tls_client_auth_dicomweb = "optional"
            [archive]
            dir = "/tmp/dicom"
            "#,
        cert = cert.display(),
        key = key.display(),
    ));
    assert!(validate(&cfg).is_ok(), "{:?}", validate(&cfg));
}

/// The certificate path with a typo in it: fatal at the listener, so it
/// has to be fatal here, where it can still be corrected.
#[test]
fn an_unreadable_frontend_certificate_is_refused() {
    let cfg = parse(
        r#"
            [frontend]
            mode = "dimse"
            tls_cert = "/nonexistent/server.pem"
            tls_key = "/nonexistent/server.key"
            tls_dimse_enabled = true
            [backend]
            mode = "archive"
            [archive]
            dir = "/tmp/dicom"
            "#,
    );
    let err = validate(&cfg).unwrap_err().to_string();
    assert!(err.contains("tls_cert"), "{err}");
    assert!(err.contains("cannot read"), "{err}");
}

#[test]
fn a_certificate_that_is_not_certificate_pem_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let (_, key) = tls_material(dir.path());
    // The classic slip: cert and key the right way round in the editor,
    // the wrong way round in the file.
    let cfg = parse(&format!(
        r#"
            [frontend]
            mode = "dimse"
            tls_cert = '{key}'
            tls_key = '{key}'
            tls_dimse_enabled = true
            [backend]
            mode = "archive"
            [archive]
            dir = "/tmp/dicom"
            "#,
        key = key.display(),
    ));
    let err = validate(&cfg).unwrap_err().to_string();
    assert!(err.contains("holds no certificates"), "{err}");
}

/// Material for a listener this instance does not run is not its problem.
#[test]
fn an_unused_certificate_path_is_not_checked() {
    let cfg = parse(
        r#"
            [frontend]
            mode = "dimse"
            tls_cert = "/nonexistent/server.pem"
            tls_key = "/nonexistent/server.key"
            tls_dimse_enabled = false
            [backend]
            mode = "archive"
            [archive]
            dir = "/tmp/dicom"
            "#,
    );
    assert!(validate(&cfg).is_ok(), "{:?}", validate(&cfg));
}

// ── SCP defaults ──────────────────────────────────────────────────────────

#[test]
fn scp_config_defaults_match_spec() {
    let scp = ScpConfig::default();
    assert_eq!(scp.ae_title, "DICOM-GATEWAY");
    assert_eq!(scp.host, "0.0.0.0");
    assert_eq!(scp.port, 11112);
    assert_eq!(scp.max_pdu_length, 262_144);
    assert_eq!(scp.max_associations, 10);
}
