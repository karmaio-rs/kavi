# Kavi Macros

> Status: work in progress. Not yet ready for production use

Provides `controller` and `middleware` for handlers that declare their services, `singleton`, `scoped`, and `shared` for service factories, `Provider` for registering a struct's fields as instances, `Section` for configuration loaded from the environment, `HttpStatus` for error statuses, and `TypedPath` for routes and URI generation. Import them through `kavi`, or through `kavi::dispatch`, `kavi::services`, `kavi::config`, and `kavi::routing`; the API contracts are documented in rustdoc.
