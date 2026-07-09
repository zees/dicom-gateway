/*
 * DICOM Gateway: A DICOM gateway translating DIMSE <-> DICOMWeb
 * Copyright (C) 2026 IHE-RO Tooling Group
 *
 * This program is free software: you can redistribute it and/or modify
 * it under the terms of the GNU Affero General Public License as published by
 * the Free Software Foundation, version 3.
 *
 * This program is distributed in the hope that it will be useful,
 * but WITHOUT ANY WARRANTY. See the GNU Affero General Public License
 * for more details (https://www.gnu.org/licenses/).
 */
use std::sync::Arc;

use tracing::{Event, Level, Subscriber};
use tracing_subscriber::{layer::Context, Layer};

use super::state::{GatewayState, LogLevel};

pub struct TuiLogLayer {
    pub state: Arc<GatewayState>,
}

impl TuiLogLayer {
    pub fn new(state: Arc<GatewayState>) -> Self {
        Self { state }
    }
}

impl<S: Subscriber> Layer<S> for TuiLogLayer {
    fn on_event(&self, event: &Event<'_>, _ctx: Context<'_, S>) {
        let level = match *event.metadata().level() {
            Level::TRACE => LogLevel::Trace,
            Level::DEBUG => LogLevel::Debug,
            Level::INFO  => LogLevel::Info,
            Level::WARN  => LogLevel::Warn,
            Level::ERROR => LogLevel::Error,
        };

        let mut visitor = MessageVisitor { message: None, fields: Vec::new() };
        event.record(&mut visitor);

        let mut line = visitor.message.unwrap_or_default();
        for (k, v) in visitor.fields {
            line.push(' ');
            line.push_str(&k);
            line.push('=');
            line.push_str(&v);
        }

        self.state.push_log(level, line);
    }
}

struct MessageVisitor {
    message: Option<String>,
    fields:  Vec<(String, String)>,
}

impl tracing::field::Visit for MessageVisitor {
    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        if field.name() == "message" {
            self.message = Some(format!("{value:?}"));
        } else {
            self.fields.push((field.name().to_string(), format!("{value:?}")));
        }
    }

    fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
        if field.name() == "message" {
            self.message = Some(value.to_string());
        } else {
            self.fields.push((field.name().to_string(), value.to_string()));
        }
    }

    fn record_i64(&mut self, field: &tracing::field::Field, value: i64) {
        self.fields.push((field.name().to_string(), value.to_string()));
    }

    fn record_u64(&mut self, field: &tracing::field::Field, value: u64) {
        self.fields.push((field.name().to_string(), value.to_string()));
    }

    fn record_bool(&mut self, field: &tracing::field::Field, value: bool) {
        self.fields.push((field.name().to_string(), value.to_string()));
    }
}
