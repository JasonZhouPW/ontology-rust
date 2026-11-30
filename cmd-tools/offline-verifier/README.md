# Ontology Rust 离线验证器

本机节点的初始化、同步、持久化、查询接口和实测记录见[本地节点开发说明](../../docs/development/rust-local-node.md)。

以 Go 提交 `fd2b069f` 为对照，对固定主网区块的交易逐笔解码、计算哈希及验签。Rust 与 Go 单独读取相同的原始区块。Go 使用仓库的 Block.Deserialization、signature.Verify 和 validation.VerifyTransaction，打开主网 chain ID 检查。逐笔结果覆盖下表所列字段。历史执行规则与状态根的覆盖情况见[主网硬分叉兼容范围](../../docs/development/rust-local-node.md#主网硬分叉兼容范围)。

## 实现范围

| 路径 | 验证内容 |
|---|---|
| 区块 | 头部双 SHA-256、随块提供的各公钥签名、交易重复检查、交易 Merkle 根及完整消费输入 |
| 原生 Invoke | NeoVM / WASM 调用封装、付款人、启用高度 20,951,000 前后的额外签名人规则 |
| Deploy | NeoVM 标志 0、1 和 WASM 标志 3，代码与五个元数据字段的长度限制。WASM 检查确定性指令集、函数体、浮点限制、env 导入签名、唯一 invoke() 导出及 start 限制。使用与 Wagon 内嵌 Rust 校验器相同的 wasmi 与 wasmparser 版本 |
| EIP-155 | 主网 58 的受保护 legacy RLP 编码、Keccak 交易哈希、secp256k1 恢复付款人、low-s、nonce 范围、gas 价格及 GWei 换算 |
| 交易见证 | P-256 ECDSA/SHA-256 与 Ontology Ed25519 公钥及签名，单签及 1 ≤ M ≤ N ≤ 16 的门限脚本（多签 N ≥ 2）。先按算法、再按该算法的公钥顺序构造签名地址，前 M 个签名各需匹配一个尚未使用的位置。历史样本覆盖 5-of-7 |

验证边界为只读区块和交易。确认记账人资格、法定人数、治理系统交易验证、账户余额、合约执行及状态根需要额外账本上下文。原型支持上述见证编码；其他曲线或编码报错。普通 CLI 单文件上限为 32 MiB。WASM 与 Go 的一致性证据来自已测样本；Go 还调用 Wagon 的校验和编译流程。

主网创世块按固定原始字节验证。Go 参考程序重新调用主网创世构造器，Rust 验证固定创世头哈希及 10 笔系统交易的 Merkle 根。`compare.py` 另行比较高度 0 至 5 的逐笔输出，然后运行 59 块对照语料。运行中的 Rust 节点默认从创世启动。

## 主网样本与逐笔核对

testdata 的文件名为十进制区块高度。按高度获取节点 REST 响应，将 Result 从十六进制解码即得原文件。SHA256SUMS 固定每个样本，脚本还核对两个仓库检查点的区块哈希。新增样本按公开 OEP-4 部署时间、EVM 交易记录、创世多签账户的交易记录及历史交易索引定位，并保留完整区块。此法有意提高稀有交易的比例。[公开区块接口示例](https://dappnode1.ont.io:10334/api/v1/block/details/height/16720441?raw=1) · [交易索引](https://docs.ont.io/developer-tools/api/explorer-api/transactions)

59 个区块、6,465 笔交易、590 个头签名通过。每笔的哈希、类型、交易字节数、见证数和门限、付款人原始字节、nonce、gas price 和 gas limit 均一致。每个完整区块的哈希及交易根也相同。两个程序均拒绝八个反例，覆盖头与交易签名、截断与尾随数据、Deploy 标志、WASM 文件头、EIP 签名标量和门限签名。

| 每块交易数 | 区块 | 交易 | InvokeNeo | InvokeWasm | DeployNeo | DeployWasm | EIP-155 | 含门限见证的交易 |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| 0 | 4 | 0 | 0 | 0 | 0 | 0 | 0 | 0 |
| 1 | 41 | 41 | 28 | 0 | 5 | 0 | 8 | 16 |
| 2–9 | 9 | 27 | 15 | 4 | 0 | 2 | 6 | 4 |
| 10–99 | 3 | 35 | 11 | 24 | 0 | 0 | 0 | 0 |
| 100+ | 2 | 6,362 | 32 | 6,330 | 0 | 0 | 0 | 0 |

门限见证为交易的附加属性，最后一列已包含在前面的交易计数内。两个最高密度区块分别有 586 和 5,776 笔交易；后者占全部交易的 89.4%。

## 原生复现

从本目录执行。首次构建需要取得依赖，样本、校验及计时均可离线使用。

```sh
python3 build_native_reference.py /tmp/ont-native-go
cargo build --release --locked
file /tmp/ont-native-go target/release/ont-offline-verify
python3 compare.py /tmp/ont-native-go target/release/ont-offline-verify
python3 compare.py /tmp/ont-native-go target/release/ont-offline-verify --bench --output /tmp/ontology-benchmark.csv
cargo test --locked
```

Go 构建脚本通过临时 go build overlay 将离线流程用不到的两个 JIT 入口替换为返回错误的实现；仓库提供的 macOS JIT 静态库仅支持 x86_64。Go 原有默认的解释器部署校验流程保持启用。早期另用原始库构建的 x86_64 Go 程序核对了最初的 56 块语料，其输出与 ARM64 Go 逐字节相同。x86_64 程序只用于此项校验。

单独查看区块时，将一个或多个 .bin 文件作为程序参数。每行以高度、区块哈希、交易根、头签名数、交易数开头，后接按顺序排列的每笔交易。交易字段依次为哈希、见证数、交易类型、nonce、gas 价格、gas 上限、付款人、交易分类、门限列表和原始字节数。

## 计时方法

Apple M1 Pro，macOS 原生 arm64，Go 1.25.5，rustc 1.93.1 release。两个 Mach-O 程序均已用 file 检查架构。Python 对照完成后依照两端一致的交易字节数切分原始区块，并检查交易边界处的交易计数。各程序先读入同样的样本包再开始计时。每组先预热，使用相同重复次数进行七轮测量，轮间交替先后顺序。统计量为七轮中位耗时。

交易组测量单笔重新解码、计算哈希和验证。区块组还包含头验签、交易根重建和逐笔输出文本的构造。进程启动、读盘、网络和终端输出均在计时之外。原始每轮重复次数及纳秒数见 benchmark.csv。测试数据量反映采样选择，无法据此估算主网节点吞吐量。

## 本机实测结果（原 56 块计时样本）

| 分组 | 样本数 | 单位 | Go | Rust | Rust / Go 耗时 |
|---|---:|---|---:|---:|---:|
| 全部区块 | 56 | ms/块 | 53.12 | 37.61 | 0.708 |
| 其余区块（剔除含 WASM Deploy 的一个区块） | 55 | ms/块 | 14.86 | 37.57 | 2.528 |
| 0 笔/块 | 4 | ms/块 | 1.25 | 2.49 | 1.997 |
| 1 笔/块 | 38 | ms/块 | 1.92 | 4.75 | 2.478 |
| 2-9 笔/块 | 9 | ms/块 | 263.11 | 6.03 | 0.023 |
| 10-99 笔/块 | 3 | ms/块 | 2.92 | 5.91 | 2.025 |
| 100+ 笔/块 | 2 | ms/块 | 336.34 | 891.27 | 2.650 |
| invoke-neo | 83 | µs/笔 | 550.25 | 1,337.27 | 2.430 |
| invoke-wasm | 6358 | µs/笔 | 97.92 | 268.51 | 2.742 |
| deploy-neo | 5 | µs/笔 | 321.59 | 277.32 | 0.862 |
| deploy-wasm | 2 | µs/笔 | 1,182,071.23 | 5,301.10 | 0.004 |
| eip155 | 14 | µs/笔 | 46.30 | 173.40 | 3.745 |
| threshold | 20 | µs/笔 | 1,606.94 | 4,316.23 | 2.686 |

同一批区块的总耗时对部署交易的权重敏感。高度 16,720,441 含两笔 WASM Deploy 和两笔 EIP-155。Go 在解释器中运行嵌入的 Rust WASM 校验器，并经 Wagon 校验、编译；原型在本机直接调用 Rust 校验库。这组结果体现了验证路径的成本差异。门限多签样本来自同一主网账户。

加入三个 Ed25519 区块后的 59 块按 SHA256SUMS 顺序输出，全量逐笔文本 SHA-256 为 `fd750d42bdb97625318ef1b2dc4b4f1a175280c5898603246c34a5cf0a4eae31`。上表保留原 56 块的计时结果。

## WASM Deploy 接入实验

后续模块级实验覆盖 16 个主网高度和 13 个规则控制用例，包含 Go→Rust 原生桥接的实测与共识接入边界。[详细报告](wasm-study/README.md)
