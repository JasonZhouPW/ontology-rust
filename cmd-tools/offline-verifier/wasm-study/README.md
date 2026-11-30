# WASM Deploy 模块校验与 Go 接入实验

实验基于 Ontology 提交 `fd2b069f` 的解释器校验路径。每次以原始模块字节作为输入，测量模块层的接受或拒绝和耗时。部署交易的签名、元数据长度、账户状态和执行结果属于其他验证步骤。

## 样本

根据主网合约和 OEP 代币索引中的合约类型、创建时间及高度线索，定位包含 Deploy 交易的区块，从节点返回的交易中提取类型 208、VmType 3 的 Payload.Code。先从 dappnode1 取得原文，再用 dappnode2 逐项核对高度、区块哈希、交易 ID、VM 类型及模块字节。mainnet.csv 保留每次部署的出处，modules/ 按 SHA-256 命名。两台公共节点属于同一运营方。这批按索引选取的样本覆盖 16 个高度、17 笔部署、17 个不同模块，高度从 8,342,885 到 16,720,441，大小从 19,527 到 153,237 字节。[可复核的原始区块示例](https://dappnode1.ont.io:10334/api/v1/block/details/height/8342885)

controls.py 另外生成 13 个小型 WASM 模块。正例为无参无返回值的 invoke，以及签名正确的 env 函数调用。负例分别覆盖缺少导出、导出名错误、多余导出、导出内存、存在 start、invoke 带参数、invoke 带返回值、导入模块名错误、未知宿主函数、宿主签名错误和浮点操作。它们检验预先约定的规则。源码中的部署大小上限为 512 KiB；本批数据不能说明接近该上限时的行为。

## 三条执行路径

| 程序 | 实际执行内容 |
|---|---|
| Go 参考 | ReadWasmModule 的 InterpVerifyMethod，包含导入解析、Ontology 入口规则、Wagon 校验、解释执行嵌入式 Rust 校验器及 CompileModule |
| 独立 Rust | 原型的 validate_wasm，自行检查入口及宿主约定，直接调用固定版本的 WASM 校验库 |
| Go→Rust | 经临时 go build overlay，将解释器分支内 VerifyWasmCodeFromRust 这一个调用换成 cgo 静态库调用。Go 端依然执行导入解析、入口规则、Wagon 校验和最终编译 |

桥接库的 wasmi 0.5.1 和 wasmparser 0.39.2 与 Wagon 的内嵌校验器源码锁定版本相同，调用顺序和确定性选项也一致。FFI 借用 Go 字节切片，在同步调用结束前保持其存活；Rust 在 ABI 边界捕获可展开的 panic。实验在本地离线参考程序中构建。Go 节点源文件及其正常构建入口没有改动。

## 原生 ARM64 测量

Apple M1 Pro，Go 1.25.5，rustc 1.93.1 release，三个可执行文件均经 file 确认为 Mach-O arm64。每条路径先跑一轮预热，再测五轮。每轮轮换三个实现的先后顺序，并调整模块顺序。单次计时从内存中已有字节开始，到返回判定为止，包含 Go→Rust 调用与最终 Go 编译；独立 Rust 计时仅含其自身的校验流程。文件读取、哈希、结果打印和进程启动均在计时区间外。进程异常或内部校验错误使实验失败，不计为预期拒绝。

results/decisions.csv 提供逐个样本的预期、三端判定、各自的中位耗时及接入加速倍数。results/timings.csv 提供五轮的原始纳秒记录。主网接受样本和规则控制样本分列，极短的拒绝路径不用于推算部署加速。

## 复现

在 offline-verifier 目录执行。默认使用已固定的本地语料；最后一条命令可联网复核来源。

```sh
cargo build --release --locked
python3 build_native_reference.py /tmp/ont-wasm-ref
python3 build_native_reference.py /tmp/ont-wasm-bridge --native-wasm
file /tmp/ont-wasm-ref /tmp/ont-wasm-bridge target/release/ont-offline-verify
python3 -B wasm-study/run.py /tmp/ont-wasm-ref target/release/ont-offline-verify /tmp/ont-wasm-bridge --output /tmp/ont-wasm-results
python3 -B wasm-study/verify_sources.py
```

## 结果与接入判断

三个实现逐例判定一致，17 个主网模块及 2 个正例全部通过，11 个负例全部拒绝。每个样本在三个实现的五轮重复中均保持同一判定，合计 450 次计时判定。另将最终桥接构建接回原型的区块入口，与 Go 参考和独立 Rust 重放上一轮的 56 块、6,462 笔交易，三份完整输出的 SHA-256 均为 `c7a36b80ed4370768f18918ac4502f6a62643761f7b8ae22b3aa364cb53fdd20`。主网模块的来源可按 mainnet.csv 的 SHA-256 关联到 decisions.csv 和 timings.csv。

| 主网接受样本 | 各模块中位耗时的中位数 | 各模块中位耗时范围 | 相对 Go 加速的中位数 |
|---|---:|---:|---:|
| Go 参考 | 723.15 ms | 509.59–3,549.85 ms | 1× |
| 独立 Rust | 3.26 ms | 1.96–16.45 ms | 220.06× |
| Go→Rust，含 Wagon 校验和编译 | 10.28 ms | 6.67–63.24 ms | 72.29× |

按模块计算五轮中位耗时后再相除，桥接加速为 51.22–83.07 倍。逐轮配对的 85 次主网模块比较全部更快，最小加速 18.60 倍。把同一轮的 17 个耗时加总，参考路径用时 18.09–20.15 秒，桥接路径用时 0.25–0.48 秒，各轮总加速分别为 73.90、71.64、74.46、38.50、52.04 倍。收益方向稳定，幅度有波动。这里计的是部署模块校验，不可换算为整节点吞吐量。

**建议在隔离的回放节点先做影子校验**，继续以现有 Go 路径作为权威判定。实验支持的最小接口是 InterpVerifyMethod 中的嵌入式校验步骤。交易验证、账本处理和解释器合约部署共用 ReadWasmModule；保留外层导入解析、Ontology 规则和最终 Wagon 编译，可避免在这些入口各自维护规则。调用合约使用的 NoneVerifyMethod 及 JIT 校验是独立路径。

正式成为共识判定前，需解决两个尚未验证的问题。第一，原内嵌校验器在有内存、调用深度、gas 和执行步数限制的 Wagon VM 中运行；直接执行的本机静态库有不同的资源与错误语义。可捕获的 panic 也不能隔离进程级故障。影子验证适合放在有硬资源上限的独立工作进程，并单列超时和内部错误。第二，本轮只测了 macOS ARM64 和有限的公开语料。应在目标 Linux 架构复核，覆盖更长的历史部署窗口及合约内创建/迁移入口，再决定是否允许原生结果参与出块和同步。
