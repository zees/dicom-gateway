// Append a suffix to the Series Description of every instance sent to this
// pipeline's AE title, before it is forwarded to the backend.
//
//   [[frontend.scp.pipelines]]
//   ae_title = "ADD-SUFFIX"
//   script   = "pipelines/examples/append_series_description.rhai"
//   [frontend.scp.pipelines.params]
//   suffix = " [via gateway]"
//
// Try it without a network:
//   dicom-gateway --config config.toml pipeline-test --ae ADD-SUFFIX --out out/ some/dicom/folder

fn parameters() {
    #{
        suffix: #{ type: "string", default_value: " [via gateway]", label: "Suffix",
                   help: "appended to the Series Description" },
    }
}

fn on_receive(ctx, ds) {
    let suffix = ctx.params.suffix;
    let current = ds.get("SeriesDescription") ?? "";
    if current.ends_with(suffix) {
        return;                 // nothing returned: forwarded unchanged
    }
    ds.set("SeriesDescription", current + suffix);
    ds                          // the changed dataset is forwarded instead
}
