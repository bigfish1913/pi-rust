# rpi-runtime

Host-independent model catalogs, provider-scoped credentials, model/thinking
selection and private execution bindings. Hosts supply configuration, storage,
environment values and already-loaded provider implementations. No CLI, terminal
or dynamic-library loader is required.

Use `RuntimeConfig::resolve` with a `ModelRequest`, `ProviderRegistry` and
`ValueSource`. The returned providers implement `rpi_ai::Provider` and can be
registered with an Agent or Harness. Public catalogs omit private request headers.

See `examples/embedded.rs` and `docs/architecture/reusable-runtime.md` in the
repository for the migration boundary and storage adapters.

## 简体中文

`rpi-runtime` 管理模型目录、按服务商隔离的凭据、模型和推理强度选择，以及私有执行绑定。宿主提供配置、存储、环境变量和已加载的服务商实现。可独立于 CLI、终端和动态库加载器使用。

向 `RuntimeConfig::resolve` 传入 `ModelRequest`、`ProviderRegistry` 和 `ValueSource`。返回的服务商实现 `rpi_ai::Provider`，可注册到 Agent 或 Harness。公开目录省略私有请求头。

迁移边界和存储适配方式见仓库中的 `examples/embedded.rs` 和 `docs/architecture/reusable-runtime.md`。
