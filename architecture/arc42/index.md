# dicom-gateway — arc42 Architecture Documentation

| # | Section | Contents |
|---|---|---|
| 1 | [Introduction and Goals](01_introduction_and_goals.md) | Purpose, requirements overview, quality goals, stakeholders |
| 2 | [Constraints](02_constraints.md) | Technical and organisational constraints |
| 3 | [Context and Scope](03_context_and_scope.md) | Business and technical context, interfaces, supported mode combinations |
| 4 | [Solution Strategy](04_solution_strategy.md) | Key technology and design decisions, guiding principles |
| 5 | [Building Block View](05_building_block_view.md) | Binaries, process decomposition, key modules and traits |
| 6 | [Runtime View](06_runtime_view.md) | Startup, admission, query, retrieve, store, push, delete / changes, FHIR, config restart |
| 7 | [Deployment View](07_deployment_view.md) | Platforms, multi-instance folders, network layouts, ports, owned files |
| 8 | [Crosscutting Concepts](08_crosscutting_concepts.md) | TLS/mTLS, auth, async model, streaming, SOP classes, limits, observability, errors, config |
| 9 | [Architecture Decisions](09_architecture_decisions.md) | ADR-01 … ADR-18 |
| 10 | [Quality Requirements](10_quality_requirements.md) | Quality tree and scenarios |
| 11 | [Risks and Technical Debt](11_risks_and_technical_debt.md) | Known risks (incl. STRIDE summary) and debt |
| 12 | [Glossary](12_glossary.md) | Domain and technical terms |

## Related documentation

- [User manual](../../doc/manual/index.md): installation, configuration reference, authentication, TLS, operations
- [DICOM Conformance Statement](../../doc/dcs/02_toc.md)
- [STRIDE threat analysis](../../doc/stride/index.md)
- [OpenAPI specification](../../doc/openapi.yaml): DICOMweb HTTP frontend
- [INSTALL.md](../../INSTALL.md): building, deployment layout, services
- Plan documents in [`src/doc/`](../../src/doc/): design reasoning per feature
