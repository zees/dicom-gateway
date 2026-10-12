// Give every instance the attributes a target insists on, before it is
// forwarded: each attribute in `defaults` that is missing or empty is set to
// the configured value. Values already present are left alone.
//
//   [[frontend.scp.pipelines]]
//   ae_title = "FILL-IN"
//   script   = "pipelines/examples/add_missing_attributes.rhai"
//   [frontend.scp.pipelines.params.defaults]
//   InstitutionName      = "Example Hospital"
//   ReferringPhysicianName = "UNKNOWN"
//   AccessionNumber      = "NONE"

fn parameters() {
    #{
        defaults: #{ type: "map", required: true, label: "Attributes to fill in",
                     help: "keyword = value; set where an instance lacks it or has it empty" },
    }
}

fn on_receive(ctx, ds) {
    let defaults = ctx.params.defaults;
    let changed = false;
    for keyword in defaults.keys() {
        let value = ds.get(keyword);
        if value == () || value == "" {
            ds.set(keyword, defaults[keyword]);
            changed = true;
        }
    }
    if changed { ds }           // otherwise nothing: forwarded unchanged
}
