# Ontology Rust 节点原型

项目包含 Rust 离线验证器、本地 redb 节点、VBFT 跟随验证和 native 合约的 Go/Rust 差分用例。节点可选择主网或 Polaris。完整的 NeoVM、EVM、治理执行和历史状态根验证仍在开发中。

## 构建与本地启动

```sh
cd cmd-tools/offline-verifier
cargo build --release --locked
cargo test --release --locked
work=$(mktemp -d)
./target/release/ont-offline-verify --network polaris node init "$work/polaris.redb"
./target/release/ont-offline-verify --network polaris node status "$work/polaris.redb"
```

Rust 构建使用本仓库的 Cargo.lock 和固定历史样本。Go 对照测试依赖 Ontology 源码布局。复现时可在一个单独的 Go 基线检出中放置本仓库的 `cmd-tools/offline-verifier` 目录，在该目录构建 Rust release 后执行 `python3 -B build_native_reference.py /tmp/ontology-go-ref --test-native`。[Go 基线](https://github.com/ontio/ontology/tree/fd2b069fd855228711065604e7939096e3295eed)

[开发文档与兼容范围](docs/development/rust-local-node.md) · [离线验证器及测试说明](cmd-tools/offline-verifier/README.md) · [许可证](LICENSE)
