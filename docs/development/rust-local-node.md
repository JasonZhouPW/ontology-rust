# Rust 本地节点开发说明

Rust 节点默认使用 Ontology 主网，启动时可用 `--network polaris` 选择测试网。两网均内置创世块，也支持指定可信锚点，支持 Ontology TCP 节点发现、回环 HTTP 同步、VBFT 跟随验证、持久化交易池和 WASM 合约预执行。区块导入、网络同步和交易入池复用 Rust 解码及验签代码，运行时无需 Go 进程。通过 `node` 子命令操作。[命令入口](../../cmd-tools/offline-verifier/src/node/mod.rs)

## 从创世提交原生状态（2026-12-01）

本机 ARM64 用暂停同步时保存的 redb **副本**做了两层核对。Go 独立执行 6,512 个主网区块（高度 0–6,511），双方区块哈希、交易顺序和最终委员会配置一致。创世之后，Rust 还对高度 **1–131** 的每个区块算出与 Go 完全相同的写集哈希，并对齐了其中全部 **32 笔交易的完整回执**。高度 **132** 的首笔公网治理 `registerCandidate` 超出当前执行范围。此后区块仍可跟随。链尖余额查询返回状态不可用，已提交的历史回执仍可按高度或交易哈希读取。[Go 独立回放](../../cmd-tools/offline-verifier/reference/replay.go) · [Rust 原生执行](../../cmd-tools/offline-verifier/src/node/native/block.rs)

| 主网高度 | 已验证的行为 |
|---|---|
| 0 | 读取固定创世交易，建立代币初始状态，从治理初始化参数提取 Auth 管理员。创世部署的六份合约元数据支持按原生别名和部署地址查询。完整创世执行根待验证。 |
| 7–16 | 8 笔 OntID 注册。核对身份和公钥存储、逐笔回执，并在高度 7 用两条 WS 连接验证匹配与不匹配的合约订阅。 |
| 19–34 | 管理员以已登记的 OntID 公钥授权。核对角色允许的方法、成员的角色凭证、存储字节和通知。 |
| 54、65 | 高度 54 转出 1,000,000,000 ONT，同时更新 ONG 释放偏移与授权额度。高度 65 通过 ONG `transferFrom` 支付 300,000 ONG。两笔交易均经原有验签入口。核对余额、写入及删除的键、Gas 和通知。 |
| 1–96 | 每块重新打开 Rust 账本，对照每笔完整回执、Go 实际写集的各项值及整块写集哈希。另在 0、6、7、19、53、54、65、96 检查账户 API。 |
| 97–131 | 从旧账本副本重放的逐块写集哈希与 Go 相同。高度 132 的交易哈希为 `f6b10544a5bc0af82d3b0274db66b6dd5b0f32f473da438973dbb2548eb52f41`。高度 183 和 202 可验证区块所带的 VBFT 配置。独立重算这两次公网选举仍依赖治理执行。 |

**数据提交与恢复。** 模式 6 在一个持久化 redb 事务中提交区块、索引、原生存储、回执和游标。普通导入先在读快照上执行，再检查账本修订号后提交。单块中任意一笔超出支持范围时，整块的原生变更都不发布。旧库首次打开时在一个事务中从原有区块补算。升级后的 `node check` 会独立重放并校验存储键值、回执、数量、游标和写集哈希。本地 `native-call` 也可从同一高度的已提交数据读取账户余额、授权和 OntID 公钥状态。测试覆盖升级后缺失存储行的检测。[redb 执行与迁移](../../cmd-tools/offline-verifier/src/node/store/execution.rs)

`node status` 的 `height` 是已保存区块高度，`native_state_height` 是从受信创世开始连续覆盖的原生状态高度。`native_write_set_hash` 对该高度按 Go 的键序和原始存储编码计算，删除也计入哈希。整链执行根仍待验证，`executed_height` 维持为空。独立高位锚点没有原生状态游标。

**执行范围。** 当前区块路径支持有限的 Go 构造器字面量调用、零 GasPrice、单个已验证见证组（含门限多签组），覆盖旧 OntID 的公钥注册、Auth 两种角色分配，以及 ONT/ONG 的 `transfer` 和 `transferFrom`。分支条件对非空块要求位于该网络新版 OntID 激活前。Polaris 从创世即使用新版，以上连续执行结果仅适用于主网样本。System 合约的 EVM 预编译桥另增加了地址 1 的 `ECRECOVER`，在两网本地 Go 原生合约用例中对照了合法签名、两种 S 编码、无效输入、返回值和剩余 Gas。

本机从 Go 仓库内的验证器目录运行以下命令。长回放应将 `COPY.redb` 替换为已停止写入的历史账本副本。线上同步可继续保持暂停。

```sh
cargo build --release --locked
python3 -B build_native_reference.py /tmp/ont-go-reference --test-genesis-sync --test-native --test-vbft
./target/release/ont-offline-verify node status COPY.redb
./target/release/ont-offline-verify node export COPY.redb | /tmp/ont-go-reference --replay
```

仍需补齐公网治理注册、奖励与换届，通用 NeoVM、WASM 和 EVM 的带状态执行及 Gas，完整状态根与跨链证明、高位 P2P 区块服务、交易池状态校验和依赖执行的外部 API。跨主网与 Polaris 硬分叉的全历史差分仍待完成。

## 由链上委托驱动的 VBFT 换届（2026-12-01）

本地创世的 `--governance POOL.json` 现在接受可选的 `balances` 对象。键为 20 字节地址的小写 wire hex，值为初始可用的整数 ONT。配置该字段后，候选人的 `stake` 作为自有质押存入治理托管余额。节点在普通块中执行签名委托，在换届块中用**已提交父块**的治理视图、交易哈希及各候选人的 `InitPos + TotalPos` 独立推导成员和席位。新委员会从下一高度生效。省略 `balances` 的创世沿用固定权益规则。[治理状态](../../cmd-tools/offline-verifier/src/node/native/staking.rs) · [委员会计算](../../cmd-tools/offline-verifier/src/node/vbft/governance.rs)

本地验证人支持 Go 构造器生成的 `authorizeForPeer`、`unAuthorizeForPeer`、`withdraw`。每笔交易包含两组等长数组，最多 1,024 对节点标识和金额，按输入顺序处理重复节点。执行器先暂存受影响的委托明细与余额，所有条目成功后才应用。普通块可包含一笔签名调用，换届块包含一笔与高度绑定的 `commitDpos`。交易通过 `node submit DB TX.bin` 入池。本地配置使用零 GasPrice、至少 20,000 的 GasLimit 和委托人本人付款。单次委托为 500 ONT 的整数倍，单节点可接受的总委托上限为自有质押的 20 倍。

撤销后何时可领取取决于权益所在栏目。尚未换届的新委托可立即解冻，候选人和共识节点的已生效委托分别经过一次、两次换届解冻。`withdraw` 可以按整数 ONT 部分领取，领取时从托管余额向委托人付款。六类委托余额全部归零后删除明细。Go 在高度 **大于** 2,800,000 时拒绝单项零额领取，本地解码器沿用该边界。

redb 的同一个事务写入区块、交易索引、活动委员会及变动后的质押状态，并移除已入块交易。通过 `node governance-state DB` 可读取委托人可用余额、托管余额、各节点委托明细，以及最近一次换届的高度、视图和种子。原生查询入口 `node native-call` 支持读取这份状态的 `getView` 和 `getAuthorizeInfo`。离线命令 `node check DB` 从创世重放签名交易及换届，然后与库中状态核对。[提交与重放](../../cmd-tools/offline-verifier/src/node/store/stakes.rs)

### 本机 ARM64 逐块对照

五个 Rust 进程通过回环 TCP 出块。Go 从同等创世分配出发，用生产 NeoVM 和治理合约执行收到的交易字节，在每次换届前调用生产函数 `getChainConfig` 读取自己的治理存储。独立 Rust 库逐块导入，从高度 1 到 29 对照父哈希、提案角色、VRF、证书、交易根、累计区块根、ONT 余额、节点身份和六类委托余额。

| 高度 | 交易与结果 |
|---|---|
| 1–4 | 初始自有质押共 1,050 ONT。委托人从 1,750 ONT 中分别向索引 4 和 1 委托 1,000 和 500 ONT，可用余额为 250，托管为 2,550。高度 4 选出的四席依次为 4、1、0、2。按旧权重生成的配置即使带有旧委员会的签名也被拒绝。 |
| 5–12 | 同一交易按索引 4、1、4 各撤销 500 ONT。高度 8 恢复成员 0、1、2、3，索引 4 的进程复用原账本和签名日志重启。高度 12 换届后，两笔可领取本金为 1,000 和 500 ONT，托管仍为 2,550。 |
| 13–16 | 一笔含 1,024 项的签名交易从索引 4 领取 524 ONT、索引 1 领取 500 ONT。委托人余额为 1,274，托管为 1,526，索引 1 的委托明细已删除。 |
| 17–29 | 领取剩余 476 ONT，两条明细均已删除。委托人余额恢复到 1,750，托管恢复到 1,050。高度 28 在父治理视图 7 下进入 Go 第二版换届逻辑。 |

本机 Darwin ARM64 的五节点用例逐块核对了五名候选人的有效权益、六类委托余额、明细是否存在和 `getAuthorizeInfo` 返回字节。四笔签名交易、七次换届和六份 redb 账本的重放检查全部通过。本次 1,024 项领取的交易为 69,880 字节，也验证了超过 65,535 字节的提案经过回环传输。另在高度 8、12、20 的父状态上分别检查提前领取、批量末项超额、重复领取，两端都拒绝。

从 Go 基线中的 `cmd-tools/offline-verifier` 目录运行以下命令。差分用例会创建临时账本与测试密钥，结束后停止验证人。[可执行差分用例](../../cmd-tools/offline-verifier/reference/testdata/vbft_stakes_test.go)

```sh
cargo build --release --locked
python3 -B build_native_reference.py /tmp/ontology-stake-go --test-vbft
```

上述对照覆盖本地创世、固定候选集和整数 ONT 本金。代理授权、动态节点注册与惩罚、治理参数变更、Gas 扣费、ONG 解绑定与奖励分配仍需接入。主网与 Polaris 跟随时不执行这份本地质押状态，整块执行状态根尚未验证，`executed_height` 仍为空。

### 同一 P-256 公钥的不同治理标识

| 环节 | 当前 Rust 行为及验证范围 |
|---|---|
| 登记与候选池 | 本地创世候选人的公钥必须是小写十六进制表示的 **33 字节压缩 P-256 点**；键和治理编号分别去重。回归测试保留完整首届委员会，再添加一个独立编号和带尾字节的候选人，创世被拒绝。公网 `registerCandidate` 已列入方法表，执行处理器仍待实现。[候选池](../../cmd-tools/offline-verifier/src/node/vbft/governance.rs) · [原生方法分派](../../cmd-tools/offline-verifier/src/node/native/services.rs) |
| 委托本金 | 本地执行按完整治理标识查节点，再按完整委托人地址查明细。`getAuthorizeInfo` 读取 Go 格式历史存储时用完整键精确查询。测试预置两条具有共同前缀的记录，各自返回自己的数值，第三个未登记键返回零。 |
| 委员会 | 本地选举按每条已接纳候选记录的自有质押与委托之和排序。公网跟随验证已发布名单，同样要求委员使用有效的 33 字节压缩公钥。仓库留存的主网配置块 **20,985,689** 和 **21,045,689** 各有 15 席，两份名单均无编号 **292** 或 **504**。测试同时覆盖了委员会拒绝带尾字节标识的情形。[委员会解析及样本测试](../../cmd-tools/offline-verifier/src/node/vbft.rs) |
| ONG 奖励 | Rust 的 `getAddressFee` 按收款地址读取已存储结果。节点额度计算及向委托人的分摊尚未实现。上述名单和本金查询均不足以判断这笔主网交易的实际 ONG 影响。 |

历史回放需要保留原始治理标识、编号和质押记录，并按当时的 Go 规则对照奖励明细及最终地址余额。按曲线点合并历史记录会改变选举输入；把本地创世的严格准入规则追溯到历史注册也会改变执行结果。此次核查使用仓库内配置块和本地用例，未重放该主网交易及其分奖状态。

## 本地固定权益委员会换届（2026-12-01）

本地创世支持可选参数 `--governance POOL.json`。首届委员会来自命令行的 K 个公钥，按顺序分配索引 0 至 K−1。创世文件同时绑定候选人的索引、压缩 P-256 公钥和固定权益。五个进程可以从同一创世启动，候补节点先跟随，在新委员会生效后自动参与投票。候选池计入创世哈希，节点还为该模式派生独立的账本标识，防止旧程序用不同的换届规则写入同一个库。[创世与在线共识](../../cmd-tools/offline-verifier/src/node/vbft/live.rs)

```bash
# 在 cmd-tools/offline-verifier 中运行，生成 5 对本地测试密钥和创世块。
B=./target/release/ont-offline-verify
work=$(mktemp -d)
pubs=()
for i in 0 1 2 3 4; do
  pubs+=("$("$B" node vbft-local-keygen "$work/$i.key")")
done
python3 - "${pubs[@]}" > "$work/pool.json" <<'PYTHON'
import json, sys
stakes = [40, 30, 30, 0, 50]
print(json.dumps({"l": 16, "candidates": [
    {"index": i, "id": key, "stake": stakes[i]} for i, key in enumerate(sys.argv[1:])
]}))
PYTHON
"$B" node vbft-local-genesis 1700000000 3 --governance "$work/pool.json" "${pubs[@]:0:4}" > "$work/genesis.bin"
```

每个公钥和索引只能出现一次。K 取 4 至 128，候选数最多 256，`l` 是 K 的整数倍，范围为 2K 至 4096。权益使用无符号 64 位整数，创世校验会拒绝前 K 名权益之和溢出的配置。首届治理视图为 1，初始洗牌种子为全零；后续使用上个换届高度的系统交易哈希。排序、相同权益的公钥比较、浮点向上取整以及席位表洗牌均按 Go 的计算顺序执行。本地创世的三个配置延时字段取零。[委员会计算](../../cmd-tools/offline-verifier/src/node/vbft/governance.rs)

| 本机 ARM64 回环检查 | 观察结果 |
|---|---|
| 五个 Rust 进程从创世到高度 7 | 各高度块哈希一致。高度 3 由初始委员会签署，索引 4 从高度 4 起取代索引 3。高度 6 第二次换届使用高度 3 的交易哈希。 |
| Go 独立计算 | 用同一组权益、治理视图及系统交易构造 Go 治理存储样本。逐块核对提案者、VRF、签名成员、交易根和累计区块根，换届块另核对完整配置、头部 JSON 字节和 `CreateGovernaceTransaction` 交易字节。 |
| 重启与拒绝 | 新成员在首轮换届后被终止，复用原账本和签名日志后重新追上。独立导入库拒绝旧委员会签署的错误 view，以及使用退出成员签名的后继块。两次拒绝均保留原链尖，随后能导入正确区块；五个节点库和导入库均通过 `node check`。 |

复现整组测试可在 Go 源码树的 `cmd-tools/offline-verifier` 下运行 `cargo build --release --locked` 和 `python3 -B build_native_reference.py /tmp/ont-go-ref --test-vbft`。多进程测试使用临时账本和回环端口。[Go 对照与恢复测试](../../cmd-tools/offline-verifier/reference/testdata/vbft_live_test.go)

这项实现覆盖固定权益下的定期换届、系统交易及证书交接。链上质押、撤资、惩罚、奖励、配置提议和非定期换届仍需要治理合约执行；节点的 `executed_height` 保持为空。主网和 Polaris 仍使用各自的历史验证规则，本次未进行公网同步或共识签名。

## 四节点本地 VBFT 出块（2026-12-01）

显式选择 `--network local:GENESIS.bin` 并给 `node serve` 加上 `--vbft-validator JOURNAL`，节点会通过回环 TCP 提案、背书和广播提交票。四节点委员会需要同一个块哈希上的三个不同成员签名，并收到至少一张提交票，才会封存区块。封存后走相同的账本导入路径，校验父块、区块根、证书与 VRF，并原子写入 redb。普通主网和 Polaris 服务仍按跟随节点运行。[在线共识实现](../../cmd-tools/offline-verifier/src/node/vbft/live.rs)

- **提案**。接收节点用本地父块和 Merkle 索引重建空交易块，校验普通块和空块两个哈希、提案者的两个签名、P2P 信封及 VRF。接收时间戳须晚于父块且最多领先本机时间十分钟。Rust 本地提案者使用父块时间加一秒，并使用带独立域标识的确定性 VRF 随机数，因此重启能重新生成原提案。
- **投票和恢复**。签名前按网络、公钥、高度和块决定检查同一个持久化日志，覆盖提案、背书和提交。重启后只可继续为该高度已锁定的块签名。重复消息和重复签名人不会增加法定人数。各会话共用容量 128 的输入队列，单条本地共识消息上限 16 KiB。节点周期性重广播已验证消息，保留上一轮消息至多十秒。
- **提案者超时**。本地轮次运行一秒后启用第一候选人，随后每五秒再启用一位后备候选人。首选节点离线时，后备节点可以完成出块。这套本地定时策略尚未覆盖 Go 的全部超时事件；若网络分区使成员已锁定不同提案，恢复连接后仍可能缺少足够签名。
- **执行范围**。该路径主动签署普通空交易块。本地网络使用独立创世文件、账本标识和 TCP 消息 magic。未配置候选池的创世达到 `MaxBlockChangeView` 时，节点会报告等待治理执行并暂停签名。带候选池的创世按上节继续换届。含用户交易的提案、独立空块回退票和状态根提交仍待接入。未知的执行状态不会被用于主动出块。

### 本机复现

在 `cmd-tools/offline-verifier` 目录下，以下 Bash 示例启动四个进程，在高度 4 需要治理交易时停在高度 3。示例核对四个 tip 后关闭后台进程，日志与数据库保留在输出的临时目录中。关闭示例后，重启同一密钥应复用其最新签名日志。

```bash
(
set -e
cargo build --release --locked
B=./target/release/ont-offline-verify
work=$(mktemp -d)
echo "$work"
pubs=()
for i in 0 1 2 3; do
  pubs+=("$("$B" node vbft-local-keygen "$work/$i.key")")
done
"$B" node vbft-local-genesis 1700000000 4 "${pubs[@]}" > "$work/genesis.bin"
net="local:$work/genesis.bin"
pids=()
trap 'for pid in "${pids[@]}"; do kill "$pid" 2>/dev/null || true; done' EXIT
for i in 0 1 2 3; do
  "$B" --network "$net" node vbft-journal-init "$work/$i.votes" "${pubs[i]}"
  "$B" --network "$net" node serve "$work/$i.redb" 127.0.0.1:0 \
    --p2p "127.0.0.1:$((24000+i))" --p2p-seed 127.0.0.1:24000 \
    --vbft-validator "$work/$i.votes" < "$work/$i.key" > "$work/$i.log" 2>&1 &
  pids+=("$!")
done
for ((attempt=0; attempt<90; attempt++)); do
  tips=()
  for i in 0 1 2 3; do
    tips+=("$("$B" --network "$net" node tip "$work/$i.redb" 2>/dev/null || true)")
  done
  if [[ ${tips[0]} == "3 "* && ${tips[1]} == "${tips[0]}" && ${tips[2]} == "${tips[0]}" && ${tips[3]} == "${tips[0]}" ]]; then
    echo "${tips[0]}"
    break
  fi
  sleep 1
done
[[ $attempt -lt 90 ]]
)
```

另一个终端可用 `--network local:/完整路径/genesis.bin node tip /完整路径/0.redb` 检查高度及哈希。

### ARM64 本地对照

四个独立 Rust 进程对三个连续块取得相同哈希。第一高度先让首选提案者离线，让后备提案者单独广播，再在形成法定人数前终止其进程。它重启后广播的提案字节相同。其余节点加入后完成提交，首选节点重新上线并追平。Go 对端通过 TCP 解码、验签三类共识消息，并独立核对各块的父哈希、VRF、不同签名人和紧凑 Merkle 树根。

反向测试使用 Go 密钥和 Go 的 VRF 实现构造提案，使用当前时间戳。Rust 重建并背书，Go 验证该背书并发回含背书集合的提交票。Rust 入账的块哈希等于 Go 预先计算的哈希。两个节点可能为同一块收集到不同的有效证书。重复导入时仍校验原高度的委员会和逐字节相同的交易体，保留首次写入的区块；票数不足的替代证书会被拒绝。测试覆盖消息级互通，未运行完整的 Go 验证人集群。独立 Rust 仓库通过 25 项 release 测试及严格 Clippy 检查。原有 104 轮历史角色对照、两种 TCP 握手下的 96 块回环同步和客户端接口回归一并通过。[Go 互操作测试](../../cmd-tools/offline-verifier/reference/testdata/vbft_live_test.go)

```sh
cargo test --release --locked
cargo build --release --locked
work=$(mktemp -d)
python3 -B build_native_reference.py "$work/go-ref" --test-genesis-sync --test-vbft
```

## VBFT 角色选择与本地提交票重放（2026-12-01）

`node vbft-round DB` 从同一个 redb 读快照读取父块、父块的 VRF 和该轮生效的委员会，输出下一高度有序的 `proposers`、`endorsers`、`committers`。换届块由旧委员会认证，从下一高度起使用新配置。历史重放按目标块的父块查找配置。主网配置块 20,985,689 和 21,045,689 都使用 15 个成员及容错参数 C=6，角色选择须兼容这组参数。角色列表表示候选顺序，实际在线主提案人还取决于连接状态和超时。[角色选择](../../cmd-tools/offline-verifier/src/node/vbft/round.rs)

`node vbft-journal-init JOURNAL COMPRESSED_PUBLIC_KEY_HEX` 创建绑定网络及 P-256 压缩公钥的独立 redb 文件。测试工具可将 32 字节原始私钥写入 `node vbft-commit-replay DB JOURNAL HEIGHT` 的标准输入，关闭输入后读取输出的 JSON。该入口要求已认证的父配置、已存储的后继块、候选提案者和本轮提交者。它为指定块生成一张新的普通提交票（`CommitForEmpty=false`，附加背书为空），仅输出序列化后的消息。封存区块没有保存原始投票时的空块标志或背书集合，因此输出不能用于还原历史现场的票。此入口供本地测试密钥使用。主网和 Polaris 节点服务以跟随者身份运行，本地验证人模式见上节。[签名入口](../../cmd-tools/offline-verifier/src/node/vbft/signer.rs)

签名器在产生签名前，以 redb 的 Immediate 持久性和两阶段提交写入高度及待签决定的摘要。重启后，同高度同决定可得到相同的签名消息，同高度冲突及低于已签高度的请求均被拒绝。账本和签名日志可独立打开。同一网络和密钥的所有进程必须共用同一份最新日志。重建日志、回滚日志快照或在多台机器各用一份副本都会失去这项保护。

本机 ARM64 的 Go/Rust 对照使用固定区块和临时生成的测试密钥，全程离线运行节点。

| 检查 | 结果 |
|---|---|
| 历史角色顺序 | 主网下一轮高度 1–97、183–185、21,045,689–21,045,691，以及 Polaris 高度 1，共 104 轮。三类角色列表逐项与 Go 生产函数 `buildPeerRoles` 相同。 |
| 提交消息 | 在本地四节点测试委员会中，Go 验证 Rust 生成的 P2P 外层签名和内层块哈希签名，重新序列化的字节一致。非当轮提交者、未存储的块、错误网络日志及错误长度的密钥均被拒绝。 |
| 进程恢复与并发 | 两个 Rust 进程从各自账本读取同高度不同的认证块并竞争同一日志，只有一个产生提交票。重启后原决定重试得到相同字节，冲突决定被拒绝。分别在事务提交前、提交后强制退出进程，验证恢复后可签的决定。该测试覆盖进程中断，未模拟物理断电。 |

独立 Rust 仓库的 release 测试 24 项通过，Clippy 在所有目标上以警告视作错误通过。以下测试从 Go 基线源码树中的 `cmd-tools/offline-verifier` 目录运行。Go 只用于对照；Rust 节点独立构建。[Go 差分用例](../../cmd-tools/offline-verifier/reference/testdata/vbft_sign_test.go)

```sh
cargo build --release --locked
cargo test --release --locked
work=$(mktemp -d)
python3 -B build_native_reference.py "$work/go-ref" --test-vbft
```

## TCP 同步、VBFT 跟随和交易池（2026-11-30）

默认启动只监听本地客户端接口。以下命令在 `cmd-tools/offline-verifier` 下的两个终端运行，分别使用新库。第二个节点通过 Ontology TCP 连接第一个节点。两个节点都从内置创世启动。要测试有高度差的节点，可先用 `node import` 将相应网络的已有连续样本导入第一个库。

```sh
./target/release/ont-offline-verify node serve /tmp/ont-peer-a.redb 127.0.0.1:0 --p2p 127.0.0.1:22038
./target/release/ont-offline-verify node serve /tmp/ont-peer-b.redb 127.0.0.1:0 --p2p 127.0.0.1:0 --p2p-seed 127.0.0.1:22038
```

| 功能 | 当前实现与边界 |
|---|---|
| TCP 发现 | `--p2p` 显式选择监听地址，`--p2p-seed` 可重复指定 IP 和端口。按网络 magic、双 SHA-256 校验和及长度校验消息。支持 Go 旧版兼容握手、地址交换、心跳和重连。会话总数上限 16，待拨号队列上限 64。运行 `node p2p-key` 可生成符合 Go 18 位工作量条件的 P-256 路由公钥，使用 `--p2p-key HEX` 在重启后复用。同支持新版握手的对端交换 `updatekadid`，校验公钥与 nonce，再通过 `findnode/findnodeack` 查询邻居。应答按目标 ID 的 XOR 距离，从已连接节点中选择最多三个地址。 |
| 区块与 VBFT | 通过 `getheaders` 定位连续区块，通过 `getdata` 按哈希下载。按已提交父块的委员会检查记账人、证书和 VRF，换届与区块原子提交。下一高度的 VBFT commit 消息须通过外层身份签名、提交者及所附背书签名验证，随后可触发下载。该消息本身不能推进账本。本地委员会可在线完成空交易块的提案、背书和提交，并在首选提案者超时后启用后备节点。公网验证人模式仍待实现。 |
| 状态承诺 | 状态树启用后要求收到非零 StateMerkleRoot，并比较内置检查点。若附跨链消息，核对父高度、版本和记账人签名。普通高度的执行根、跨链状态根仍需 VM 执行重算。当前只向其他节点供应状态树启用前的区块；启用后的区块请求返回 `notfound`。 |
| 交易池 | CLI、REST、WS、Ontology RPC、Ethereum RPC 与 TCP 共用入池逻辑。Gas 价格门槛采用 Go 默认 500，普通交易 Gas 下限 20,000，部署下限 20,000,000，EIP-155 上限 15,000,000。同付款人、同 nonce 的新价格须严格大于旧价格乘 101 再整除 100。区块确认时，在同一 redb 事务中移除已消费 nonce 及以下的待处理交易。尚未按普通区块执行后的余额、链上 nonce 或治理 gasPrice 做完整有状态准入。 |
| 账本升级 | schema 5 为待处理 EIP-155 增加付款人和 nonce 联合索引。旧池按原入池顺序重建索引，按替换规则保留交易，同步更新字节计数。升级及入池替换都使用单一持久事务，`node check` 校验索引和池内容。 |

本机 ARM64 使用临时 redb 和回环端口，所有区块来自仓库内已固定的样本。

- Go 在本地执行创世至高度 96。Rust 通过 Go TCP 握手、请求并提交后续 96 块，逐高度核对块哈希和交易顺序。换方向连接后，Go 可读取 Rust 返回的区块头与区块。分别使用旧握手和带身份交换的握手运行同一套 96 块对照。
- 两个 Rust 节点通过 TCP 同步高度 183 的换届块及 184 的继任委员会签名块。三个 Rust 节点通过 DHT 地址查询发现其他节点，并传播同一笔已签名 EIP-155 交易。重启后仍可读到待处理交易。
- 创世和高度 6 分别对照初始 ONT 账户、ONG 储备账户及空地址的 Ontology RPC、REST、WS、GraphQL 和 Ethereum RPC 结果。初版在高度 7 遇到首笔交易时返回状态不可用；模式 6 的验证结果见文首。通用 API 回归另覆盖 60 个固定区块、6,475 笔交易，其中 14 个 Ethereum RPC 交易对象与 Go 相同。

Rust 独立构建只需要该项目和 Cargo 依赖。Go 差分命令需在对应的 Ontology Go 源码树内运行。

```sh
cargo test --release --locked
cargo build --release --locked
work=$(mktemp -d)
python3 -B build_native_reference.py "$work/go-ref" --test-genesis-sync --test-native
python3 -B test_api.py "$work/go-ref"
python3 -B test_local_node.py
python3 -B test_node_features.py
```

[TCP 实现](../../cmd-tools/offline-verifier/src/node/p2p/mod.rs) · [Go TCP 对照](../../cmd-tools/offline-verifier/reference/p2p_test.go) · [接口对照](../../cmd-tools/offline-verifier/reference/api_test.go)

## 双网硬分叉与 native 合约实现（2026-11-30）

`--network mainnet|polaris` 位于 `node` 之前。网络选择同时作用于区块验签、交易池、VBFT、检查点、native 方法注册和相关 RPC。新 redb 账本在首次提交时一并保存 schema 5 和网络 ID；原型的 v1–v3 账本按原有主网解释。选错网络时打开失败。各分叉的具体数值和比较条件见下文「Polaris 与主网的分叉高度」。`node forks` 可以显示指定块上的生效条件，在检查点高度另列出 Go 固定的三种哈希。当前区块路径验证区块头哈希与 BlockRoot，执行 StateMerkleRoot 等待完整执行层。[Rust 网络配置](../../cmd-tools/offline-verifier/src/network.rs) · [账本打开与提交](../../cmd-tools/offline-verifier/src/node/store.rs)

| 合约 | 已接入 Rust 的执行范围 |
|---|---|
| ONT、ONG | 各自注册的初始化、元数据、余额、授权、转账和代扣，包括 V2；ONT 转账触发持有人 ONG 释放，另支持治理释放与 ONG 销毁。旧 ONT 转账使用该网的历史金额规则，普通 ONG 转账和两币种的授权走严格解码。 |
| OntID | P-256 与 Ed25519 格式的公钥注册，随网高切换 owner 记录版本；读取密钥状态，按协议拒绝 addProof。差分使用 P-256。 |
| GlobalParams | 初始化、查询、修改、快照、转移和接受管理员、设置 operator，按分叉开放增删已销毁合约记录。销毁记录单独保存高度。 |
| Auth | 调用合约首次设置管理员及重复设置的返回值。角色、令牌和委派尚待实现。 |
| Governance | getView、getAddressFee、getAuthorizeInfo。质押、奖励和 commitDpos 执行尚待实现。 |
| HeaderSync | 操作员初始化外链头、读写高度索引、轮换外链委员会、验签导入及跳过已存高度。已测本地 P-256 委员会；真实历史外链证书与所有 Go 支持的密钥编码尚待覆盖。 |
| CrossChainManager | createCrossChainTx 生成请求、序号、通知和跨链 Merkle 叶哈希。入链证明验证及目标合约执行尚待实现。 |
| LockProxy | 操作员绑定代理及查询代理、资产、已跨数量和上限。锁定、解锁与提款尚待实现。 |
| OntFS | 在合约可用区间执行 FsGetGlobalParam，读取默认值或存储值。文件、节点、挑战和结算尚待实现。 |
| System | evmInvoke 的调用者、见证和 Gas 检查，支持 SHA-256、RIPEMD-160、identity 三个预编译。普通 EVM 字节码及其余预编译尚待实现。 |

三个入口服务于不同的数据来源。[Rust native 调度](../../cmd-tools/offline-verifier/src/node/native/mod.rs) · [WASM 宿主](../../cmd-tools/offline-verifier/src/node/vm.rs)

- `node native-methods HEIGHT [--preexec]` 输出 Go 在该高度开放的 wire 方法名。调用尚未移植的方法会报错。
- `node native-replay REQUEST.json` 在内存中执行一批调用。请求包含 `height`、`timestamp`、`storage`、`witnesses` 和有序的 `calls`。`storage` 是十六进制逻辑键到完整序列化 StorageItem 的映射。每次调用指定 `contract`、`method`、`args`，可指定上层合约 `caller`。地址及可选的 `tx_hash` 使用 wire 字节顺序。可选的 `destroyed` 映射保存销毁高度，调用 EVM 预编译需提供 `gas`。成功输出结果、完整存储、通知、跨链哈希、销毁记录和剩余 EVM Gas。失败丢弃本批写入。见证和前置状态由本地测试提供，不能作为节点认定的交易签名或状态。
- `node native-call DB WIRE_CONTRACT METHOD ARGS_HEX` 和 WASM 的 `ontio_call_contract` 使用本地账本 tip。任意高度可查询无需状态的代币元数据。在固定创世高度，还可查询从真实初始化交易重建的代币余额、授权、供应量及全局参数。节点在后继高度要求相应的已验证执行状态。普通区块的完整 native 写集、Gas、回执和 StateMerkleRoot 尚未提交 redb，`executed_height` 仍为 null。

本机 ARM64 的 Go 对照从生产注册函数取方法，不依赖手工维护的预期清单。主网 59 个高度、Polaris 20 个高度，各比较普通执行和预执行两套注册表，共 **1,738 组**合约方法表。另在每个网络分别测试创世时间与 ONG 释放截止前一秒、当秒、后一秒。每批调用覆盖全部 11 类合约；比较所有返回字节、整个业务存储、事件顺序、跨链叶哈希、销毁标记与 EVM 剩余 Gas，并检查后续余额不足时两端都拒绝。本地 Go 还实际建立两网创世账本，核对 Rust 创世哈希、ONT 初始分配账户与 ONG 储备账户余额。另外 7 批按高度执行，覆盖旧 OntID owner 编码、小数位升级前、主网 ONG 销毁激活块，以及两网旧合约停用前一块和停用块，共 15 批状态对照通过。主网创世至 96 的本地同步和 API 回归、18 项 Rust release 单测、WASM 调用 native 获取 ONT 符号也已通过。本组是固定输入的本地差分，跨分叉的全历史执行状态仍待比对。[Go/Rust 差分用例](../../cmd-tools/offline-verifier/reference/native_test.go)

在 `cmd-tools/offline-verifier` 下复现，两网使用各自的临时账本。

```sh
cargo build --release --locked
work=$(mktemp -d)
python3 -B build_native_reference.py "$work/go-ref" --test-native
node_bin=./target/release/ont-offline-verify
"$node_bin" --network polaris node init "$work/polaris.redb"
"$node_bin" --network polaris node forks 2500000 1593302400
"$node_bin" --network polaris node native-methods 2499999
"$node_bin" --network polaris node native-call "$work/polaris.redb" 0000000000000000000000000000000000000001 symbol ''
```

## 客户端 API 与 Go 的兼容范围

以 Go 提交 `fd2b069f` 的实际注册表和处理函数为基准。服务从本地 redb 查询已提交数据，交易提交进入同一节点的持久化池。Go 只用于测试。以下命令在 `cmd-tools/offline-verifier` 目录执行，使用临时账本，从固定创世启动，仅监听本机。省略所有 peer 参数即可保持离线。

```sh
cargo build --release --locked
API_DB_DIR=$(mktemp -d)
./target/release/ont-offline-verify node serve "$API_DB_DIR/node.redb" 127.0.0.1:20336 --ws 127.0.0.1:20335 --eth 127.0.0.1:20339
```

同一 HTTP 端口接受 REST `/api/v1`、Ontology JSON-RPC `POST /`、GraphQL `POST /query` 和 Ethereum RPC `POST /eth`。使用 `--eth` 可供 Ethereum SDK 在独立端口的根路径调用，使用 `--ws` 可在独立端口建立 WebSocket 会话。两个额外监听器均可省略。浏览器客户端可从 localhost 或回环 IP 来源访问。本机原型保留单请求 1 MiB、GraphQL 深度 16 与复杂度 128、WebSocket 32 个并发会话的限制。

```sh
curl -s http://127.0.0.1:20336/api/v1/block/height
curl -s -H 'Content-Type: application/json' -d '{"jsonrpc":"2.0","id":1,"method":"getblock","params":[0,1]}' http://127.0.0.1:20336/
curl -s -H 'Content-Type: application/json' -d '{"query":"{ getBlockByHeight(height:0) { header { height hash } } }"}' http://127.0.0.1:20336/query
```

### Ontology REST、JSON-RPC 与 WebSocket

| Go 方法或功能 | Rust 行为及依赖 |
|---|---|
| `getbestblockhash`、`getblockcount`、`getblockhash`、REST/WS `getblockheight` | 从已提交链尖读取。创世的高度为 0，区块数为 1。 |
| `getblock`、`getblocktxsbyheight`、`getrawtransaction`、`getblockheightbytxhash` | 支持原始字节、完整 JSON 和按原顺序的交易哈希。REST 默认返回对象，指定 `raw=1` 返回 hex。Ontology RPC 默认返回 hex，第二参数传数字 1 返回对象。区块哈希和交易哈希分别走索引。 |
| `getmerkleproof` | 以交易所在区块的交易根为叶，返回到当前区块根的证明。从创世建库时增量维护子树，读取时检查路径与承诺根。Go 创世头的 BlockRoot 为零，使用其历史格式。非零高度锚点缺少前缀，返回错误。 |
| `getnetworkid`、`getversion` | 主网 ID 为 1，客户端版本返回实际的 Rust 构建标识。 |
| `getconnectioncount`、`getsyncstatus` | 返回本地高度、最近一次同步轮次中成功响应的 peer 数及其中的最高高度。无 peer 时后两项均为 0。统计包含已握手的 TCP 会话和可选回环 HTTP 对端。 |
| `getmempooltxcount`、`getmempooltxhashlist`、`getmempooltxstate` | 读取本机交易池。Go 的哈希列表在 JSON 中编码为每项 32 个整数。Rust 同步验签，待验证队列计数为 0，状态只列实际完成的 stateless 校验。 |
| `sendrawtransaction` | REST、RPC、WS 均可提交。重复入池幂等。链上余额、已执行账户 nonce、预执行及细分拒绝码仍有差异。TCP 支持交易广播。请求预执行会明确报错，交易不会入池。 |
| `getgasprice` | 按 Go 的 101 个高度窗口寻找最近非空块并取交易 gas 价格的整数均值。需回退到治理状态及节点 gas 配置时返回错误。 |
| REST `getallapi`、WS `heartbeat`、`getsessioncount`、`subscribe` | REST 返回实际登记的 GET 路由。每个 WS 会话可订阅已提交区块原文、区块 JSON 和交易哈希列表。超过 256 块积压时关闭会话，客户端可按最后收到的高度补查。原生状态覆盖链尖时支持订阅执行事件，可按 `ContractsFilter` 筛选；跨入未覆盖高度时向会话报告 45001，并停止该事件订阅。 |
| `getbalance`、`getbalancev2`、RPC `getbalancesv2` | 从原生执行覆盖的链尖读取余额。一次批量查询使用同一读快照，并保留地址顺序及重复项。 |
| `getallowance`、`getallowancev2` | 从已知代币状态读取指定资产、授权人和被授权人的额度。JSON-RPC 的 V2 名称沿用 Go 的旧单位；REST 的 `/allowancev2/` 也由 Go 的旧处理器响应，Action 为 `getallowance`。WebSocket 的 V2 动作使用最小单位。金额均为十进制字符串。 |
| `getunboundong`、`getgrantong` | 前者读取 ONT 合约已授予该地址的 ONG 额度，后者使用持有人整数 ONT 余额、账户上次释放偏移和查询时钟，按所在网络的截止时间计算累计待释放量。两者使用 10⁻⁹ ONG 为单位。 |
| `getoep4balance` | 待接入 OEP-4 合约执行状态。 |
| `getstorage`、`getcontractstate`、`getsmartcodeevent` | 原生状态覆盖的链尖支持 ONT、ONG、OntID、Auth 存储和六份创世部署信息；可按区块高度或交易哈希查询已覆盖的创世后回执。 |
| `getcrosschainmsg`、`getcrossstatesproof`、`getcrossstatesleafhashes` | 待持久化跨链执行结果、消息签名及专用证明树。 |

2026-12-01 在本机 ARM64 上使用 Go 的实际 JSON-RPC、REST、WebSocket 处理器对照了上述四个授权与释放接口。主网样本覆盖高度 0、6 的创世持币地址、ONT 合约和空地址，包括混合大小写资产名、Base58、40 位显示顺序 hex 及非法参数。四个新方法在两处高度共对照 150 份接口响应。两端以查询时钟计算，创世持币地址在这两处高度的 `getgrantong` 均返回 `"285897600000000000"`（10⁻⁹ ONG）；这是对该历史余额的释放估算。两个释放查询在 JSON-RPC 只接受 Base58，在 REST 和 WebSocket 也接受地址 hex。原生合约差分另覆盖正数授权和 V2 小数精度。此处记录初版测试。现有 redb 状态游标已覆盖首笔转账和 ONG 领取，实测范围见文首。[接口对照用例](../../cmd-tools/offline-verifier/reference/api_test.go) · [代币计算](../../cmd-tools/offline-verifier/src/node/native/token.rs)

标准 REST 路径可查询 `GET /api/v1`。例如 `/api/v1/block/details/hash/{hash}`、`/api/v1/transaction/{hash}`、`/api/v1/block/height/txhash/{hash}` 与 `/api/v1/merkleproof/{hash}`。RPC 错误保留 Ontology 的数字 `error`、`desc` 和 `result`。未知方法使用 Go 的 42001 / -32601 信封。Rust 对部分越界数值、超限请求及错误类型采用严格解析。全量 Go 错误字符串兼容仍待验证。[Go REST 注册表](../../http/restful/restful/server.go) · [Go RPC 注册表](../../http/jsonrpc/rpc_server.go) · [Rust 分发](../../cmd-tools/offline-verifier/src/node/api.rs)

### GraphQL 与 Ethereum RPC

GraphQL 加载随 Rust 源码交付的 Go SDL 副本，由 Rust GraphQL 引擎执行字段选择、别名、变量和片段。支持 `getBlockByHeight`、`getBlockByHash`、`getBlockHash`、`getTx`。保留 Go 的 `Uint64` 十进制字符串和交易 gas 字段的 uint32 转换。Go 的 TxType 枚举仅定义四种 Neo/WASM 类型；查询 EIP-155 的 txType 或 payload 会返回 GraphQL 错误。`getBalance` 与余额 RPC 使用同一已知状态高度。[Go schema](../../http/graphql/schema/schema.graphql) · [Rust 解析与字段映射](../../cmd-tools/offline-verifier/src/node/graphql.rs)

| Ethereum 方法 | Rust 行为及依赖 |
|---|---|
| `eth_chainId`、`net_version`、`eth_protocolVersion`、`eth_blockNumber`、`eth_syncing`、`eth_coinbase`、`eth_mining`、`eth_hashrate`、`eth_accounts`、`web3_clientVersion`、`web3_sha3` | 区分 hex quantity、十进制网络号、Keccak 和 Ontology 哈希显示字节序。主网 chain ID 为 58。accounts 按 Go 返回“不支持”错误。 |
| `eth_getBlockTransactionCountByHash/ByNumber`、`eth_getUncleCountByBlockHash/ByBlockNumber` | 交易数包含所有 Ontology 类型。按当前 Go 签名，按高度查询的参数是 JSON 数字。 |
| `eth_getTransactionByHash`、`eth_pendingTransactions`、`eth_pendingTransactionsByHash`、`eth_sendRawTransaction`、`eth_gasPrice` | 已确认的 EIP-155 交易包含发送方、块内序号、以 wei 表示的价格和签名。提交和 gas 价格回退具有上表所述的执行状态限制。Rust 的 pending 查询读取其持久化池，Go 的对应方法读取仍在验证的队列，交易可见的时间窗口有差异。 |
| `eth_getBlockByHash/ByNumber` | 支持 Go 新建主网库开始存储 Bloom 之前的区块，以及其后的纯原生交易区块。Go 仅从 EIP-155 receipt 生成块 Bloom；到达 Bloom 索引高度且块内含 EIP-155 时，明确返回缺少收据错误。按 Go 当前枚举约定，`"0x0"`、`"latest"`、`"pending"` 均指向链尖，`"earliest"` 取高度 1，创世块可按哈希查询。 |
| 按块及下标查 uncle、`eth_sign`、`eth_sendTransaction`、`eth_getProof` | 合法参数的 uncle 查询按 Go 返回 null；后三个方法按原版返回“不支持”错误。按块及下标查交易仍待实现。 |
| `eth_getBalance`、`eth_getStorageAt`、`eth_getCode`、`eth_getTransactionCount` | 在原生执行覆盖的链尖读取已提交的 ONG 最小单位余额。该前缀没有 EVM 账户变更，超出覆盖范围时返回 -32000。 |
| `eth_call`、`eth_estimateGas` | 待实现原生 EVM 执行。 |
| 交易收据、交易日志、日志筛选器、区块与交易筛选器、Ethereum 订阅、`debug_traceCall` | 待补日志索引、筛选器生命周期与 EVM tracing。 |

普通应用未实现的方法返回协议错误。余额、日志和收据不能从区块字节可靠推出。后续接入执行层时，区块、执行写集、成功或回滚的结果、收据和执行高度须在同一个持久化事务中发布。对照前应先检查两端执行至同一高度，再比较相应硬分叉两侧的状态查询和预执行结果。[Go Ethereum API](../../http/ethrpc/eth/api.go) · [Rust Ethereum RPC](../../cmd-tools/offline-verifier/src/node/eth_api.rs)

### 本机对照与重跑

57 个固定主网区块包含创世及 6,472 笔交易。逐块比较 Go 的完整 BlockInfo，逐笔比较交易的全部 JSON 字段，涵盖原生 Invoke、Neo/WASM Deploy、多签及 EIP-155。另一组测试让 Go 从创世实际执行至 96，Rust 从该临时 Go 节点读取相同的块。两端逐项比较了 24 个 Ontology RPC、22 个 Ethereum RPC、17 个 REST 和 3 个 GraphQL 请求的返回体，包括错误码、空值和数字精度。WebSocket 核对了查询与订阅确认，并在新账本提交高度 1 后验证推送。14 笔 EIP-155 交易的 Ethereum RPC 对象也与 Go 逐字段一致。以上均使用本机回环地址。[固定样本对照](../../cmd-tools/offline-verifier/test_api.py) · [处理函数对照](../../cmd-tools/offline-verifier/reference/api_test.go)

```sh
cargo test --release --locked
cargo build --release --locked
python3 -B build_native_reference.py target/go-api-reference --test-genesis-sync
python3 -B test_api.py target/go-api-reference
```

格式 1 或 2 的账本首次由新节点打开时，在一个持久化事务内升级到格式 3，回填区块哈希反查索引和从创世起的 Merkle 子树。中断时重开可重试。正在运行的旧版写者应先停止，升级后请使用新版程序访问该文件。暂停主网账本的副本已在本机完成升级并执行 `node check`，结果为 6,512 块、241 笔交易、链尖 6,511、活动委员会配置高度 202。测试只打开临时副本。

## redb 账本与崩溃恢复

当前 Rust 节点使用 redb 5.0.0，新账本使用 `ontology.meta` 的 schema 4 并保存网络 ID，旧主网账本仍可读取。本机主网跟随仍暂停。原 SQLite 归档、历史跑分和对照结果保留在后文；下列持久化规则适用于当前构建。[节点存储](../../cmd-tools/offline-verifier/src/node/store.rs)

**提交单位是一块。** 原始块和头哈希以高度为键，交易索引以 32 字节哈希为键，值包含高度、偏移和长度。活动委员会、挂起交易、入池顺序、池字节数和账本修订号也在同一 redb 文件内。得到写事务后复核修订号；若遇到需要重验交易池的激活高度，再复核入池序号。同一事务发布区块、索引和换届配置，并移除已确认或过期的交易。tip 从已提交的最高哈希表项读取。同高度重试检查原始字节，已有交易哈希冲突会中止整个事务。

**持久化时机。** 所有写事务都使用 `Durability::Immediate` 和两阶段提交。redb 先写入新页和备用提交槽并刷盘，再切换活动槽并刷盘。两次刷盘完成且 `commit()` 成功后，节点才对调用者报告成功。Unix 下首次建库还同步父目录。进程内使用共享句柄；配置为 `MultiWriter`，以支持正在服务时由独立 CLI 导入或查询，跨进程同时只允许一个写事务。此模式依赖本地文件系统的字节范围锁，以及操作系统和设备兑现刷盘语义。在 macOS ARM64 上已验证。[redb 5.0 多进程模式](https://docs.rs/redb/5.0.0/redb/enum.ConcurrencyMode.html) · [两阶段提交](https://docs.rs/redb/5.0.0/redb/struct.WriteTransaction.html#method.set_two_phase_commit)

| 中断时机 | 重开与重试 |
|---|---|
| 下载、验签或暂存索引时 | 继续使用上一个已提交高度，重新下载或重新导入未提交块。|
| 引擎正在提交时 | 由 redb 的提交槽恢复完整快照。调用方将未收到成功响应的块视为结果未知，重开后查询高度和哈希，再按相同字节重试。|
| 提交成功、调用方尚未收到响应时 | 可看到新区块及其全部关联数据。重复导入同一块幂等。|
| 介质损坏、设备丢失或文件被替换 | 保留故障文件，使用已核验的停机备份恢复到另一路径，校验其可信锚点和 tip 后再续传。已提交状态的本机副本依赖底层存储；物理断电和设备故障尚未实测。|

**离线检查与迁移。** 在 `cmd-tools/offline-verifier` 目录操作。小成本检查用 `node status DB`。独立的 `node check DB` 在打开时请求引擎校验页并处理恢复，随后在同一读快照中逐块核对父链、哈希、交易索引、池计数和委员会演进。它会扫描整个账本，耗时取决于历史长度。取证或疑似介质损坏时先复制停机文件，在副本上运行检查。`node export DB` 从稳定快照流式输出经逻辑检查的 NDJSON，消费方须检查进程退出码。账本核对覆盖当前原型实现的区块规则；完整 VM 状态根仍需独立验证。

```sh
cargo build --release --locked
python3 -B migrate_sqlite.py /path/to/stopped.sqlite /path/to/new.redb
./target/release/ont-offline-verify node status /path/to/new.redb
./target/release/ont-offline-verify node check /path/to/new.redb
```

迁移工具使用 SQLite 只读事务读取旧 v1/v2 库，校验源库，重放到目标目录中的临时 redb，按序重新提交待确认交易，逐块对比原文、哈希、索引范围和最终委员会。验证完成并刷盘后，使用同文件系统的硬链接一次性发布新文件，已存在的目标会保留。如果迁移进程在发布前被杀，可用同一条命令重试；若新文件已出现，先对目标运行 `node check` 并核对链尖。非零认证锚点若引用更早的委员会，可提供 `--config 配置块.bin 可信配置块哈希`。停机备份应复制已关闭的完整 redb 文件到独立介质，恢复时同时核对可信锚点。节点本身无需 SQLite 运行库。[迁移工具](../../cmd-tools/offline-verifier/migrate_sqlite.py)

**本机验证。** 已将本机 `target/mainnet-verified/node.sqlite` 离线迁移至同目录的 `node.redb`。Go 从创世重放后逐块匹配 6,512 块、241 笔交易，最终高度 6,511，哈希为 `a9db771f4d089d063021cb98ef34c8b480f64bf9693daf4e91c3276ceb1e936e`，活动委员会高度 202。保留了旧库，未启动公网同步。另从固定样本离线导入高度 20,911,827–20,911,843，含锚点共 17 块、7,570 笔交易，redb 导出的原始块、按序交易哈希、偏移与长度均与 Go 对照吻合。

ARM64 子进程测试选取含待确认交易的高度 182、早期换届 183、含系统交易的定期换届 21,045,689。每块分别在暂存完成、引擎第一次实际刷盘完成、提交成功三个位置强制杀进程，共 9 次。在这三个确定位置观察到的状态依次为父块、父块、新块。逐次检查已确认索引、交易池、委员会和重试幂等性；另在索引已开始写入后引入重复键，确认错误会回滚整块。测试钩子仅编入单测二进制。[崩溃测试](../../cmd-tools/offline-verifier/src/node/store/tests.rs)

## 本机运行

在仓库根目录执行。初次构建需要下载 Cargo.lock 中的依赖；以下运行示例只读取随仓库提供的区块，并只连接本机。两个终端都进入 `cmd-tools/offline-verifier`。

**终端一，从创世块初始化源节点并导入高度 1 至 5**

```sh
cd cmd-tools/offline-verifier
cargo build --release --locked
NODE=./target/release/ont-offline-verify
DB_DIR=$(mktemp -d)
"$NODE" node init "$DB_DIR/source.db"
"$NODE" node import "$DB_DIR/source.db" testdata/00000001.bin node-testdata/00000002.bin \
    node-testdata/00000003.bin node-testdata/00000004.bin node-testdata/00000005.bin
"$NODE" node serve "$DB_DIR/source.db" 127.0.0.1:18080
```

**终端二，同步跟随节点并验证结果**

```sh
cd cmd-tools/offline-verifier
NODE=./target/release/ont-offline-verify
DB_DIR=$(mktemp -d)
"$NODE" node sync "$DB_DIR/mirror.db" 127.0.0.1:18080
"$NODE" node tip "$DB_DIR/mirror.db"
"$NODE" node serve "$DB_DIR/mirror.db" 127.0.0.1:18081 127.0.0.1:18080
```

这段样本对应的链尖如下。

```text
5 7ce53556b7e44410c02e214eb699af68a4047801d4cf5ba589dec4124558e7c5
```

`sync` 和 `serve` 都能对空库自动初始化，并从已有库最后提交的高度继续。要跟随本机开启 REST 的 Go 主网节点，把上游参数设为它的回环 REST 地址（Go 节点应提供所需的历史区块）。本节示例的上游是加载固定主网区块的本机 Rust 进程。另有 Go 互操作测试，使用仓库的 Go 账本及 REST 处理函数作为上游。`sync` 追到请求开始时对端报告的高度后退出。`serve DB 监听地址 上游地址` 在查询服务运行时持续跟随。某个上游仍有积压时接着处理下一批，所有上游追平或暂不可用时等待一秒。上游暂时不可用时，本地已入库数据仍可查询；恢复后从已提交的 tip 续传。使用 Ctrl-C 停止服务，重启时沿用原数据库文件。没有上游参数的 `serve` 可以与单独的 `node import` 进程配合使用。

## 数据接口

只监听数值形式的回环 IP。成功响应的 JSON 包含 `Action`、`Error: 0`、`Desc` 和 `Result`。已注册的 Go REST 路由通过 JSON 的 Error 报告缺块、缺交易和参数错误，HTTP 状态通常为 200。未知路径返回 HTTP 404。提交签名交易使用下文的 POST 接口。这里实现了 Go REST 中用于本地同步与原始数据查询的接口子集。[HTTP 服务与同步逻辑](../../cmd-tools/offline-verifier/src/node/http.rs)

| GET 路径 | Result |
|---|---|
| `/api/v1/block/height` | 已提交的最高高度 |
| `/api/v1/block/hash/{height}` | 节点展示顺序的区块哈希 |
| `/api/v1/block/details/height/{height}?raw=1` | 原始区块的十六进制字符串 |
| `/api/v1/transaction/{hash}?raw=1` | 从原始区块按索引提取的完整交易字节，以十六进制返回 |

## 验证与持久化

1. `init DB` 导入内置的 4,000 字节创世块，并重算区块头哈希和交易 Merkle 根。在同一个事务里写入高度 0、10 笔系统交易的索引和初始 7 席 VBFT 委员会。固定主网创世哈希为 `1b8fa7f242d0eeb4395f89cbb59e4c29634047e33245c4914306e78a88e14ce5`。只有与内置字节完全相同的创世块可使用创世无签名规则。原始样本已与当前 Go 的主网构造器逐字节比对；Rust 运行时无需下载创世块。显式使用 `init DB HEIGHT HASH FILE` 可从其他受信锚点启动。已有库不能通过重复初始化更换锚点。[Go 创世块构造](../../core/genesis/genesis.go) · [主网历史样本来源](https://dappnode1.ont.io:10334/api/v1/block/details/height/0?raw=1)
2. 导入和同步共用 Rust 区块验证入口，检查支持的头签名、交易签名、重复交易和交易 Merkle 根。同步会先比对本地 tip 与上游同高度哈希，然后检查每个返回区块的高度、父哈希和内容。遇到断档或冲突会停止本轮写入。
3. 每个区块在独立的 redb 写事务中与其交易索引一起提交。索引保存交易哈希、高度、原始区块内偏移和长度。tip 直接取最后一个已提交区块，进程中断后可继续。批量导入中途失败时，此前已提交的完整区块保留。[存储实现](../../cmd-tools/offline-verifier/src/node/store.rs)
4. 同一高度、相同原始字节可重复导入；同高度字节冲突会报错。初始化已有库只接受其原始锚点。数据库用 redb 表名、类型和 schema 版本识别。

### 节点发现

`serve DB 监听地址 [种子地址 ...]` 接受最多 16 个种子。带种子的节点轮询 `GET /api/v1/node/peers`，取得对端的锚点哈希和地址表，学习同锚点的数值回环地址。列表包含监听地址和最多 16 个其他候选地址；它表示可尝试的地址，进程重启时从配置的种子重新发现。每轮每个上游最多提供 64 块。未启用 VBFT 时，节点只从显式配置的种子同步。启用后也可从发现的对端接收区块，每块都走同一个验证和入库入口。这个地址交换协议仅供本机 Rust 节点使用，尚未实现 Go 主网 P2P 的握手和地址广播。

### VBFT 跟随验证

从创世启动时，节点直接使用创世块中的委员会检查后续区块。若选择非零高度的自定义锚点，默认信任指定上游并验证区块自带公钥的签名。要检查签名人资格，先初始化一个只含锚点的新库，再绑定锚点对应的受信配置块。以下命令在 `cmd-tools/offline-verifier` 下运行。

```sh
NODE=./target/release/ont-offline-verify
DB_DIR=$(mktemp -d)
DB="$DB_DIR/vbft.db"
"$NODE" node init "$DB" 21097338 \
  81cd31920a4f75c9efe66733cf57a97074d92af79d0b4bfea19992f87f1420fe testdata/21097338.bin
"$NODE" node enable-vbft "$DB" node-testdata/21045689.bin \
  c60929fb41ca4250ed54cb09dde62fbbcb22ca608a672f6d2fd2bd6098f37650
"$NODE" node import "$DB" testdata/21097339.bin
"$NODE" node status "$DB"
```

自定义锚点模式下，调用者分别信任锚点哈希和配置块头哈希，Rust 检查锚点指向的配置高度。认证导入会检查连续的父哈希、递增的时间戳和上一块生效的委员会。在主网高度 20,000,000 前，Go 要求至少 `C+1` 个有效签名，允许同一公钥提供不同签名字节；从该高度起，要求至少 `N - (N-1)/3` 名不同签名人。两条路径都会逐个验证签名。

Go 的历史账本同步以区块头证书为依据。Rust 还使用提议者公钥、当前高度和上一块 VRF 值验证证明。创世时期的 Go 依赖 `ontology-crypto v0.9`，使用基于 SHA-512 的 P-256 VRF；近期证明使用基于 SHA-256 的实现。为兼容历史区块，原型在旧票数规则期间接受这两种可验证的证明，新票数规则期间只接受近期格式。这里的兼容范围描述跟随端读取历史证书的行为；早期提案软件切换 VRF 的精确高度尚未确定。[Go 账本验证](../../core/store/ledgerstore/ledger_store.go) · [Go 提案验证](../../consensus/vbft/service.go) · [Rust 验证](../../cmd-tools/offline-verifier/src/node/vbft.rs)

定期换届时，旧委员会验证配置变更块，块内须为 Go 按该高度构造的唯一 `commitDpos` 系统交易。区块、交易索引和新委员会在同一 redb 事务中提交；下一高度使用新配置。配置来自已获法定签名的块头。节点尚不能从治理合约状态独立推导选举结果，也不持有共识私钥或参与提案、投票、超时换轮和出块。历史固定样本的原始字节取自 dappnode1，区块头哈希另用 dappnode2 核对，两者属同一运营方。本机测试从文件读取。[配置块原文](https://dappnode1.ont.io:10334/api/v1/block/details/height/21045689?raw=1) · [配置块哈希](https://dappnode2.ont.io:10334/api/v1/block/hash/21045689)

### 交易池

用 `node submit DB SIGNED_TX.bin` 或 `POST /api/v1/transaction` 提交完整签名交易。HTTP 请求使用 `Content-Type: application/json` 和 `{"Data":"<原始交易十六进制>"}`。成功返回交易哈希，`node pool DB` 或 `GET /api/v1/mempool` 列出待确认哈希，`GET /api/v1/mempool/{hash}` 返回待确认交易原文。POST 的预执行参数暂未实现。

入池按本地下一高度解码并验签，拒绝多余字节、已确认交易和超限输入。再次提交同一有效交易返回同一哈希。全池最多 4,096 笔、32 MiB 原始数据，单笔上限 1 MiB。追平上游后，每轮每个对端最多拉取 16 笔缺失交易，逐笔核对广播哈希并重新验签。区块提交与对应待确认交易出池原子执行。节点重启后保留池内容。入池仅表示通过无状态检查，余额、账户 nonce、最低费用和基于账本状态的执行仍待接入。定期换届系统交易只在对应的已认证区块导入路径处理。

### WASM 虚拟机

`node call DB 部署交易哈希 输入十六进制` 从本库已确认的 WASM Deploy 交易提取原始模块；`node preexec DB MODULE.wasm 输入十六进制` 可测试单独的模块。两者先校验部署格式，再用 Rust Wasmi 调用 `invoke()`，高度和时间戳取自本地 tip。以下示例执行高度 16,720,441 部署的真实合约并查询代币符号。

```sh
NODE=./target/release/ont-offline-verify
VM_DIR=$(mktemp -d)
"$NODE" node init "$VM_DIR/vm.db" 16720441 \
  90e974a2cc8e3f39a3f67dafb491b2320de53b4decc8e1dfedbefba720e55243 testdata/16720441.bin
"$NODE" node call "$VM_DIR/vm.db" \
  2b7cf00949b0e276260e0e8f35cad502689abee8c454d5787c2105069cfbeba8 0673796d626f6c
```

结果中的 `output` 为 `0573744f4e54`，按合约 ABI 解码为 `stONT`。已实现输入长度、读取输入、区块时间和高度、SHA-256、返回值，以及调用 native 合约、读取子调用返回值和返回长度三个接口。执行到未实现的宿主调用会报出其名称；例如该合约的 `totalSupply` 需要历史存储。每次调用最多 1,000,000 个本地 fuel 单位、16 MiB 线性内存、4,096 个表元素和单次 1 MiB 宿主 I/O。`fuel_used` 是解释器的执行计量，与主网 Gas 的换算尚未实现。此入口仅做预执行，未接入区块状态提交、NeoVM 或 EVM。[执行实现](../../cmd-tools/offline-verifier/src/node/vm.rs)

## Native 合约、金额边界与 VM 安全检查（2026-11-30）

以下为本轮实现前的检查记录。Go 基线为 `fd2b069f`。生产入口注册 11 类 native 合约：ONT、ONG、OntID、GlobalParams、Auth、Governance、HeaderSync、CrossChainManager、LockProxy、OntFS 和 System。各合约开放的方法受高度影响。当时 Rust 完整实现的状态机为 **0/11**。当时的原型可以验证交易签名、识别部分治理交易并查询已存区块，无法据此验证扣款、到账、授权额度、ONG 释放、合约事件或执行状态根。NeoVM 和 EVM 的完整状态执行也尚未接入。[Go 注册入口](../../smartcontract/service/native/init/init.go) · [Rust VBFT](../../cmd-tools/offline-verifier/src/node/vbft.rs)

### 合约转账与历史整数截断

| 处理路径 | 当前 Go 源码及本地核验范围 |
|---|---|
| ONT 旧版 `transfer` | 主网高度 **≤ 17,370,000** 对非负金额保留历史低 64 位解码。**17,370,001** 起以 `IsUint64` 检查完整值，超范围即返回错误，整批解码成功才进入扣款逻辑。历史修复提交为 `86738c44`。这个兼容开关属于 ONT 旧版转账，不能推广至所有方法。[高度定义](../../common/constants/constants.go) · [调用入口](../../smartcontract/service/native/ont/ont.go) · [数值解码](../../smartcontract/service/native/utils/serialization.go) |
| ONG 旧版转账、授权与代扣 | 当前源码中，ONG 旧版 `transfer` 以及 ONT、ONG 的旧版 `approve`、`transferFrom` 走严格金额解码。代扣还要核对见证、扣减授权和发送方余额。[ONT 金额结构](../../smartcontract/service/native/ont/states.go) · [ONG 入口](../../smartcontract/service/native/ong/ong.go) · [余额和授权更新](../../smartcontract/service/native/ont/utils.go) |
| V2 转账 | 使用非负大整数表示最小单位。ONT、ONG 分别检查本币供应上限，同一个金额用于发送方减账与收款方加账。余额不足时减法返回错误。整币和小数在存储与事件中采用不同表示，跨实现对照须统一到最小单位。[金额类型](../../core/states/native_token_balance.go) · [V2 解码](../../smartcontract/service/native/ont/states.go) |
| 失败与提交 | Go 的 Invoke 入口在合约成功后提交业务缓存并发布合约事件。失败交易仍可能按规则收取 Gas。原生嵌套调用出错时，输入、通知、跨链哈希和上下文的恢复有独立的高度规则，主网 20,770,894 起执行相应清理。[交易处理](../../core/store/ledgerstore/tx_handler.go) · [原生调用上下文](../../smartcontract/service/native/native_service.go) |

**本机 ARM64 回归。** 严格数值解码覆盖负数、零、1、最大 `uint64` 及更大整数。另一个测试经 Go NeoVM 和账本 Invoke 入口执行普通 ONT 批量转账，两个账户初始余额为 7 和 3。转 4 再转 2 后，重新读取账本得到 1 和 9，两个转账事件分别记录 4 和 2。转 4 再转 4 时第二笔余额不足，账本读回 7 和 3，失败回执无转账事件。测试使用内存账本、零 Gas 价格、预置签名人和创世时间戳，以单独验证代币记账。历史攻击交易及调用方合约内部记账未重放。[整数边界测试](../../smartcontract/service/native/utils/serialization_test.go) · [账本转账与回滚测试](../../smartcontract/service/native/testsuite/ont_suite_test.go)

### 资金释放和 VM 资源

- **ONG 释放。** 检查了 ONT 转账触发的释放区间和已领取时间偏移更新。Go 的 `native/utils` 和 `native/testsuite` 既有用例覆盖截止点、分段累计、治理释放及 V2。当时仅运行 Go 测试。本轮新增的两网释放截止点差分见下文；跨块持久化防重领仍待验证。[释放计算](../../smartcontract/service/native/utils/unbind_ong.go) · [释放测试](../../smartcontract/service/native/utils/unbind_ong_test.go)
- **Rust 交易池。** 入池和检查持久化待处理交易时以 `checked_mul` 验证 `GasLimit × GasPrice`，与 Go 的乘积范围检查对齐。该规则不参与历史区块解码。合约转账金额由执行层另行解释。[Go 入池](../../txnpool/proc/txnpool_actor.go) · [Rust 入池](../../cmd-tools/offline-verifier/src/node/store.rs)
- **Rust 只读 WASM。** 宿主读取先扣本地 fuel 并验证线性内存范围，SHA-256 直接读取已检查的切片。写入输入时先验证目标范围。实测内存边界、fuel 耗尽，以及同一进程中真实 stONT 合约的状态查询报错后再次调用 `name` 成功。该测试覆盖调用隔离，未测长期内存泄漏。fuel 限额只约束计量范围内的执行，部署解析和整个进程的资源消耗还需单独评估。部署路径依赖的 `parity-wasm` 已由维护者弃用，更换解析器前需要历史接受与拒绝样本对照。[Rust 宿主接口与测试](../../cmd-tools/offline-verifier/src/node/vm.rs) · [RustSec 维护状态](https://rustsec.org/advisories/RUSTSEC-2022-0061.html)
- **Go VM 与其他历史路径。** 本机通过 `vm/neovm`、`vm/neovm/types`、`vm/evm`、`native/ont`、`native/utils` 及 `native/testsuite` 的测试。最后一个包使用临时 Go overlay 禁用仓库附带的 x86_64 WASM JIT，以原生 ARM64 运行 NeoVM 与 native 逻辑。JIT 未测。另查到 OntFS 旧费用公式使用固定宽度乘法，其普通方法在主网 20,770,894 起停用，历史执行仍需逐高度对照。[旧费用公式](../../smartcontract/service/native/ontfs/fee_calc.go) · [OntFS 注册门槛](../../smartcontract/service/native/ontfs/init.go)

Rust release 单测 18 项通过，另通过只读 WASM 的 CLI 测试、格式检查及 Clippy。仍需用同一批主网交易对照 Rust 与 Go 的业务成功或失败、扣款与到账、调用合约自身记账、授权、费用、事件和执行状态根，尤其要覆盖 17,370,000 两侧。当前结果只支持将 Rust 作为区块与签名验证原型。

## Go actor 与 Rust 同步路径

Go 的 VBFT 取池和提案验交易调用 `RequestFuture` 后立即等待 `Result()`，调用者超时上限为 10 秒。交易池 actor 在同一消息处理路径等待验证结果。需要有状态验证但账本高度落后时，处理函数每秒检查一次账本高度；调用者超时不会取消这段循环，同一 actor 的后续消息可能继续排队。历史区块下载使用独立的 P2P 同步管理器，允许多个请求在途，按序调用 `ledger.AddBlock`。[共识取池](../../consensus/actor/actor.go#L35) · [等待账本高度](../../txnpool/proc/txnpool_server.go#L460) · [区块同步](../../p2pserver/protocols/block_sync/block_sync.go#L760)

2026-11-30 在 Apple M1 Pro 上对 Go 提交 `fd2b069f` 做单调用方微基准。池内保留一笔已验证交易，分别直接调用 `server.getTxPool(true, 10)` 和经真实交易池 actor 调用 `GetTxnPool(true, 10)`，每次检查返回了同一笔交易。关闭 Info 日志，每组运行五轮，以下为各轮平均耗时的中位数。

| 取池路径 | 每次耗时 | 每次堆分配 |
|---|---:|---:|
| 直接调用 | 0.153 µs | 48 B，4 次 |
| actor 请求并等待回复 | 2.813 µs | 560 B，16 次 |

每次取池多约 2.66 µs。该实验未施加邮箱竞争，也不包含网络、交易验签、状态执行和落盘。旧版 Rust 跟随节点逐块下载、验签并提交 SQLite，验签发生在写事务内。新版把下载与验签并行化，保留单写者按高度提交。完整 Go 节点和 Rust 节点尚无同等执行负载下的端到端吞吐对照。[Rust 下载循环](../../cmd-tools/offline-verifier/src/node/http.rs#L44) · [Rust 写事务](../../cmd-tools/offline-verifier/src/node/store.rs#L156)

## 从创世同步的并发实现与 ARM64 基准

下载线程按高度分工。每条通道最多持有一个正在下载、验签或等待交付的块，四条通道通过容量为零的 Rust 通道与提交线程交接。当前高度尚未就绪时，较高块等待，下载窗口不会持续增大。每份候选区块拥有原始字节及与其对应的已验证交易偏移。下载线程和 Rayon 工作线程都不持有数据库写事务。服务模式在各个同步批次与对端之间复用同一 Rayon 池，线程数取可用并行度与 4 的较小值。[同步入口](../../cmd-tools/offline-verifier/src/node/http.rs)

区块间可以同时验签。交易密集块按原始顺序解析，每批最多 256 笔；批内达到 16 笔时，共用 Rayon 池并行验证见证或恢复 EIP-155 签名，按输入顺序收集结果。每块仍须通过所有签名、重复交易与 Merkle 根检查。治理系统交易在这个阶段仅被识别，是否允许纳入区块由提交线程根据已提交的上一块委员会与换届计划决定。[区块验证](../../cmd-tools/offline-verifier/src/main.rs)

提交线程在 redb 读快照内检查父块、委员会证书、VRF、时间和换届，随后释放快照。取得写事务后再次比对账本修订号；并发导入已经推进时重新读取，重复块逐字节核对。在额外签名人规则切换前还会在锁外复验交易池，并用入池序号和账本修订号检测这段时间的并发修改。区块、交易索引、待确认交易清理和新委员会仍在同一事务提交。乱序测试延迟高度 1 并让高度 3 校验失败，验证只提交至 2；修复数据源后两个同步进程同时续传至 9。[提交实现](../../cmd-tools/offline-verifier/src/node/store.rs) · [并发回归](../../cmd-tools/offline-verifier/test_local_node.py)

**SQLite 历史基准口径。** Apple M1 Pro、原生 ARM64 release、Rust 1.93.1、Go 1.25.5。旧版基线为修改前实际构建的二进制，SHA-256 为 `59307ee82da4148ed0c6ac1bddf0705522cc0fc61c456b14aa971b3185dc0063`。新旧版本从同一回环 HTTP 服务读取预先加载的主网原始区块；每次创建新库，使用相同的 SQLite 默认持久化设置，仍逐块提交。时间包含启动同步进程、HTTP、验签及落盘。每个区间先分别预热一次，随后交替先后顺序运行七轮，计时期间不运行写锁探针。

- **创世段**从空库建立高度 0，并下载高度 1–96，共 101,556 字节、18 笔交易；另有 10 笔创世交易。
- **交易密集段**预先初始化高度 20,911,827 的可信锚点并绑定高度 20,865,689 的委员会，计时下载高度 20,911,828–20,911,843，共 2,983,654 字节、7,556 笔交易。该段用于观察大块验签，窗口以外的历史未参与计时。

| 区间 | 串行基线中位数 | 并行版中位数 | 加速比 | 同步吞吐（旧 → 新） |
|---|---:|---:|---:|---:|
| 从空库到高度 96 | 0.39806 s | 0.18924 s | 2.10× | 241 → 507 个下载块/s |
| 历史密集段，16 个下载块 | 2.27132 s | 0.65421 s | 3.47× | 3,327 → 11,550 笔交易/s |

七轮中两个区间的每一对都由并行版先完成。创世段七轮耗时范围为旧版 0.3733–0.4237 s、新版 0.1801–0.3003 s；密集段分别为 2.1677–2.6962 s 和 0.6341–0.9937 s。加速比以两组中位数相除。回环重放反映本机下载、验证和数据库提交的综合耗时，公网带宽、上游限流及其他区块的交易分布会改变结果。

另在密集段各跑一轮，由独立 SQLite 连接约每毫秒尝试一次 `BEGIN IMMEDIATE` 并立即回滚。观测到其他写者连续无法取得写权的最长区间，旧版 **1,939.71 ms**，新版 **25.84 ms**。这是有竞争时的采样时间窗，可能合并相邻事务，也可能遗漏短暂释放，不能精确归因到单个区块的持锁时长。

两个区间共核对 114 个高度（含创世块及密集段锚点）。Go 参考程序与前后两版 Rust 的逐块验证输出逐字节相等，包括头哈希、交易根、签名数量以及逐笔解码和验签字段。每一轮再从 SQLite 读取所有高度，分别核对哈希、原始区块和每笔交易的哈希、次序、偏移与长度，并执行完整性检查。另以 Go 账本执行并提交创世至 96 的区块，再由 Rust 直接从 Go REST 接口同步。这里检验 Rust 跟随、验签与落盘；Rust 主网状态根重放仍未实现。

在 `cmd-tools/offline-verifier` 目录运行以下命令。脚本从本地固定样本重放，无需访问公共节点。新增历史样本来自 dappnode1 的按高度查询接口，脚本校验归档摘要。本机串行基线保存在 Cargo 的构建目录中；在其他机器复测需准备同架构的优化前 release 二进制并替换第一个参数。[基准脚本](../../cmd-tools/offline-verifier/bench_sync.py) · [历史数据来源](https://dappnode1.ont.io:10334/api/v1/block/details/height/96?raw=1)

```sh
cargo build --release --locked
REF_DIR=$(mktemp -d)
python3 -B build_native_reference.py "$REF_DIR/go-ref" --test-genesis-sync
python3 -B bench_sync.py target/sync-benchmark/serial-59307ee8 \
  target/release/ont-offline-verify "$REF_DIR/go-ref" --rounds 7
```

## 主网硬分叉兼容范围

核对基线为仓库内的 Go 提交 `fd2b069f`。当前 Rust 原型可复核受支持的区块、交易和签名，从可信锚点跟随部分主网历史。它还不能从创世重放并独立验证主网状态。以下高度以 Go 的主网配置为准。[主网常量](../../common/constants/constants.go) · [网络配置](../../common/config/config.go)

| 规则 | 当前覆盖与证据 |
|---|---|
| 20,000,000，VBFT 区块头签名门槛 | Go 在此高度从 `C+1` 及旧的重复公钥处理切换到新法定人数和不同签名人。Rust 按待验区块高度选择新旧规则，单测覆盖 19,999,999 与 20,000,000 的票数及重复签名人策略，真实区块联调覆盖创世初期和新规则下的换届。尚未从创世连续追至这一分叉。[Go 区块头验证](../../core/store/ledgerstore/ledger_store.go#L483) |
| 20,951,000，额外签名人 | Rust 按区块高度处理额外签名人声明与已验证地址集合。单测在激活前一块和激活块分别检查应接受、应拒绝的已签名交易；历史样本包含前一块、激活块和后一块。[Rust 边界测试](../../cmd-tools/offline-verifier/src/main.rs#L514) |
| 交易池的升级过渡策略 | Go 在本地 tip 20,950,991 至 20,950,999 拒收多个签名组的交易，并在 tip 低于 13,920,000 时拒收 EIP-155 入池。Rust 已按已提交 tip 对新入池交易执行这两项规则，并按下一高度验证交易签名。入池策略和已打包区块的有效性需分别对照。[Go 入池策略](../../txnpool/proc/txnpool_actor.go#L152) · [Rust 入池路径](../../cmd-tools/offline-verifier/src/node/store.rs#L311) |
| 执行与状态升级 | Rust native 调度使用实际高度停用旧合约，并按高度切换代币精度和 ONT 旧金额解码。状态哈希、NeoVM 指令、Gas 取整、完整治理和 EVM Prague 仍缺少全节点历史执行验证。 |
| 主网检查点 | 在 20,942,351 和 20,951,014，Go 核对区块哈希、BlockRoot 和执行所得 StateMerkleRoot。Rust 在离线验块、导入、同步和离线查账入口均核对区块头哈希与 BlockRoot。创世起步的账本在提交每个后继块前还独立重算 BlockRoot。Rust 尚不能计算这两个高度的执行状态根。[Go 检查点](../../core/store/ledgerstore/checkpoint.go#L40) · [离线对照](../../cmd-tools/offline-verifier/compare.py#L12) |

### Polaris 与主网的分叉高度

下表取自 Go 基线 `fd2b069f` 的配置和实际调用条件。节点需先确定网络。主网 network ID 为 1，EIP-155 chain ID 为 58，Polaris 分别为 2 和 5851。Rust 启动时固定网络，创世块、chain ID、VBFT 门槛、入池策略、额外签名人和检查点均从所选配置读取。Polaris 已与 Go 比较创世块和初始代币分配，后继真实区块的连续重放尚待验证。[网络配置](../../common/config/config.go) · [协议常量](../../common/constants/constants.go)

| 规则 | 主网 | Polaris | Go 的生效条件 |
|---|---:|---:|---|
| 状态 Merkle 树起算 | 3,000,000 | 0 | 起算高度本身有专门的初始化逻辑 |
| NeoVM HASKEY 和读到 EOF 的处理 | 6,300,000 | 0 | 旧语义持续到该高度，下一块切换 |
| Gas 取整 | 8,500,000 | 0 | 高于门槛时启用 |
| OntFS、旧 API 与自治注册、OntID 更新 | 8,550,000 / 8,600,000 / 9,000,000 | 均为 0 | 各入口分别判断 |
| 节点成本、销毁合约跟踪 | 9,400,000 / 11,700,000 | 均为 0 | 节点成本的不同方法分别使用严格和包含边界的比较 |
| ONT/ONG 增加小数位、ONG 销毁方法开放 | 13,920,000 / 19,500,000 | 均为 0 | 交易执行与预执行的方法注册条件有区别 |
| 治理费用分配修正 | 16,490,000 | 0 | 高于门槛时启用 |
| ONT 旧版转账严格检查金额 | **17,370,001** | **1** | 表中是第一块使用新规则的高度 |
| VBFT 新法定票数 | 20,000,000 | 0 | 从门槛高度起选择新规则，创世另行验证 |
| EVM Prague | 20,800,000 | 2,230,000 | 含激活块 |
| 停用旧 native 方法、原生调用出错时清理上下文 | 20,770,894 | 2,500,000 | 含激活块 |
| 额外交易签名人 | 20,951,000 | 2,644,300 | 区块验签按当前块高，入池另有过渡窗口 |
| 账本检查点 | 20,942,351 / 20,951,014 | 2,643,676 | 仅该块核对区块哈希、BlockRoot 和执行 StateMerkleRoot |
| ONG 持有人释放时间门槛（UTC） | 2020-07-07 00:00 | 2020-06-28 00:00 | 使用区块时间戳，不按区块高度换算 |

Go 代码还有配置表以外的历史分支。治理在 414,100 切换部分方法，在高度大于 2,800,000 时改变提款处理，另有按治理 view 判断的条件。EVM 在高度恰好 13,920,628 且满足 Gas 调整条件时执行一次特殊退款。这些调用处没有按网络区分，是否触发要看相应链的交易和执行上下文。[治理实现](../../smartcontract/service/native/governance/governance.go) · [EVM 退款](../../smartcontract/service/evm/state_transition.go) · [检查点](../../core/store/ledgerstore/checkpoint.go)

本机 ARM64 分别加载两网 Go 配置，检查 Prague 生效前一块和激活块、LockProxy 方法在停用前后的注册、chain ID、金额门槛和额外签名人配置。Rust 复核暂停的主网账本时，自创世至 6,511 的 6,512 块、241 笔交易与 Go 逐块对应，委员会更新高度为 183 和 202。`node status` 的 `anchor_height`、`height` 表示本地原始区块覆盖区间，`executed_height: null` 表示 Rust 尚未提交任何执行状态。高位锚点缺少此前的 Merkle 子树，无法从创世独立重算整段 BlockRoot。恢复同步时会重新核对保存范围内的固定检查点区块头。两网均未完成 Rust 执行状态对照。[两网 Go 回归](../../smartcontract/service/native/testsuite/network_forks_test.go) · [Rust 账本校验](../../cmd-tools/offline-verifier/src/node/store.rs)

## 本机测试记录

2026-11-30，Apple M1 Pro，macOS ARM64，Rust release 构建。

| 检查 | 实测结果 |
|---|---|
| 从 Go 同步 | Go 账本调用主网构造器初始化创世块，执行并提交高度 1 至 96 的真实区块。空 Rust 库通过本机 HTTP 请求 Go 的区块高度、哈希和原始区块，最后的高度和哈希与 Go 账本一致。[互操作测试](../../cmd-tools/offline-verifier/reference/genesis_sync_test.go) |
| 创世冷启动与续传 | 空库启动时写入 10 笔创世交易，连续同步至高度 2。终止跟随进程并推进源节点，重启后追到高度 5；另一个空库直接运行 `sync` 得到相同 tip。高度 0 至 5 的 Go/Rust 验证输出逐字节相同。测试未执行创世系统合约或重放到主网链尖。 |
| 双节点同步和恢复 | 两个独立进程通过 127.0.0.1，同步 21,097,338 至 21,097,343。跟随进程被终止期间源节点继续导入；跟随进程重启后追平。最终两个库的链尖一致，跟随库有 6 块、6 笔交易，SQLite 完整性检查通过。 |
| 查询与重复操作 | 已知高度的哈希、原始区块、指定交易的 242 个原始字节均与样本一致；当前实现查询未知高度返回 HTTP 200 和错误码 44003。重复初始化同一锚点、重复同步和重复导入均未增加记录。 |
| 拒绝与回滚 | 错误锚点、断档、截断区块、错误父哈希与请求高度不符均被拒绝。模拟交易索引写入失败时，区块一同回滚；解除写入故障后重试成功。 |
| 原型回归 | release 单元测试 9 项通过。另以本机 Go 参考程序重放 56 个历史区块、6,462 笔交易，完整输出逐字节一致，SHA-256 为 `c7a36b80ed4370768f18918ac4502f6a62643761f7b8ae22b3aa364cb53fdd20`。 |

新增功能在同一台 ARM64 主机用 release 构建实测。

| 检查 | 结果 |
|---|---|
| 三节点发现与故障切换 | 跟随节点通过唯一配置的种子学到源节点。种子进程退出后，跟随节点从源节点取回 5 个新块并验证全部证书和 VRF，追至 21,097,343。 |
| VBFT 与换届 | 样本委员会 15 席，门槛 11 票。单测覆盖票数不足、重复或陌生签名人及 VRF 的提议者、前序值和高度不匹配。另从 21,045,688 重放到 21,045,690，验证定期换届，在模拟索引写失败后确认旧委员会保留，重试成功。 |
| 交易池 | 同一已签名交易提交两次只留一条，能跨节点传播。截断交易被拒绝；交易入块后，哈希从池中消失且可从链上索引查询。种子退出时仍在池中的交易可从其库重新读出。 |
| WASM | 历史合约的 `name`、`symbol` 分别返回 `Staked ONT`、`stONT`；需要历史存储的查询报错；循环执行耗尽 fuel 后退出。 |
| 旧库和回归 | v1 库在事务中升级为 v2，原 tip 保留。双节点重启恢复测试及原有 56 个区块与 Go 的逐笔回归均通过。 |

在 `cmd-tools/offline-verifier` 目录运行以下测试。两个 Python 脚本仅使用临时数据库、工作区样本及系统分配的回环端口，结束时关闭测试进程。[双节点回归](../../cmd-tools/offline-verifier/test_local_node.py) · [三节点、换届和 VM 联调](../../cmd-tools/offline-verifier/test_node_features.py)

```sh
cargo build --release --locked
cargo test --release --locked
python3 -B test_local_node.py
python3 -B test_node_features.py
```

在同一目录复现 Go 创世对照和跨语言同步。命令使用上面构建的 release Rust 二进制及临时 Go 账本。

```sh
REF_DIR=$(mktemp -d)
python3 -B build_native_reference.py "$REF_DIR/go-ref" --test-genesis-sync
python3 -B compare.py "$REF_DIR/go-ref" ./target/release/ont-offline-verify
```

## 真实主网跟随与暂停记录（2026-11-30）

本机 M1 Pro、ARM64 release，Go 基线为 `fd2b069f`。Rust 从固定创世起步，通过回环只读中继从 `dappnode1.ont.io:10334` 的 HTTPS REST 获取实际主网区块。按要求于 15:16（北京时间）停止下载，最终数据库包含高度 **0–6,511**，共 **6,512 块、241 笔交易**。本机 Go 从自己的创世构造器出发，重新执行、提交同一段历史，逐块核对哈希和交易顺序，并核对最终委员会。最终哈希为 `a9db771f4d089d063021cb98ef34c8b480f64bf9693daf4e91c3276ceb1e936e`。SQLite 完整性和外键检查均通过。[跟随采样器](../../cmd-tools/offline-verifier/live_sync.py) · [只读对照工具](../../cmd-tools/offline-verifier/audit_mainnet.py) · [Go 账本重放](../../cmd-tools/offline-verifier/reference/replay.go)

| 项目 | 本次实测 |
|---|---|
| 资源与速度 | 从 15:04:19 开始每约 5 秒采样，149 次。最后一次采样为 746.18 秒、高度 6,478，平均 **8.68 块/秒**，含中断重启。Rust 子进程 RSS 采样中位数 5.75 MiB，最大 6.44 MiB（剔除启动瞬间的首样本）。停止后主库逻辑大小 8.41 MiB，文件系统分配 9.06 MiB。RSS 仅统计 Rust 子进程，中继和对照进程未计入；真实峰值可能落在采样间隔内。 |
| 创世段换届 | 原版止于 182。183 携带新配置且其配置高度指回 183；Go 读取内嵌配置，原 Rust 要求指回旧配置。修复后从空库越过 183、202 两次换届，最终活动配置高度 202。保留了 182–184 原始块作回归。[换届校验](../../cmd-tools/offline-verifier/src/node/vbft.rs) · [回归](../../cmd-tools/offline-verifier/test_node_features.py) |
| 强制中断恢复 | 在途下载期间对本次 Rust 子进程发出 SIGKILL，重开原库恢复到 1,359，哈希为 `b5373ff4db76a8e72abe276b8e2be3ba97312613a68c64535183c2b389397f31`，活动配置仍为 202。重新向上游核对该高度后继续提交，直到人工停止。覆盖进程崩溃；机器掉电、磁盘写满及文件系统损坏仍待测试。 |
| 实时链尖 | 单独从可信锚点 21,097,844 启动，跟随当场新产生的 6 块至 21,097,850。这 7 块共 0 笔交易。检查了区块哈希、证书及活动委员会，并从第二个公共端点核对。这一段和创世库独立。 |

### 高位硬分叉与委员会窗口

每处使用 H−2 的可信区块以及它引用的历史委员会作锚点，依次导入至 H+2。原始块取自 dappnode1，哈希、按序交易及配置从 dappnode2 核对；两端点同属一个服务域。本机 Go 另行验算区块哈希、交易根、交易签名及锚点后的委员会证书。首次测试的 19 个窗口中 **16 个完整匹配**（含锚点共 80 块、139 笔交易），**3 个窗口出现真实主网分歧**。窗口遇到首次拒绝后停止该窗口，继续检查其他窗口。[对照入口](../../cmd-tools/offline-verifier/audit_mainnet.py) · [Go 分叉常量](../../common/constants/constants.go)

| 结果 | 高度或窗口中心 | 覆盖 |
|---|---|---|
| 一致 | 20,000,000、20,951,000 | 法定人数、额外签名人激活前后真实正样本 |
| 一致 | 21,045,689 | 旧委员会认证换届块，随后由新配置验证后继块 |
| 一致 | 20,942,351、20,951,014 | 已核对 Go 固化检查点的区块哈希。执行状态根未在 Rust 中重算 |
| 一致 | 3,000,000、8,600,000、9,000,000、9,400,000、11,700,000、13,920,000、16,490,000、17,370,000、19,500,000、20,770,894、20,800,000 | 已打包区块的头、交易与证书。升级后的 VM、Gas 和治理状态转换仍需独立执行对照 |
| 首次拒绝，现已修复 | 6,300,000、8,500,001（窗口中心 8,500,000）、8,550,000 | 三块各有一笔 Ed25519 交易，公钥前缀为 `14 19`、签名方案为 `0a`。加入 Ed25519 后完整复测三个窗口，含锚点共 15 块、15 笔交易，逐笔及换届配置与 Go 一致。[公钥解码](../../cmd-tools/offline-verifier/src/main.rs) |

停止后的数据在本机 `cmd-tools/offline-verifier/target/mainnet-verified/`，包含 `node.sqlite`、采样 CSV、`follow.log`、`boundaries.log`、`tip.log` 和 `verified-at-stop.log`。从验证器目录执行以下命令可完全离线复核保留的库。

```sh
python3 -B audit_mainnet.py target/mainnet-verified/go-ref ledger target/mainnet-verified/node.sqlite
```

## SQLite 原型的性能、安全性及存储选型记录（迁移前，2026-11-30）

### SQLite 实际占用多少时间

暂停节点后，将原库以只读模式打开，在同一台 ARM64 主机的临时代码副本中给已有 release 路径加计时点。预读高度 1–6,511 的原始字节，逐块调用 `Candidate::from_peer` 和 `Store::commit`。每轮使用新的磁盘 SQLite 库、实际项目链接的 rusqlite、默认回滚日志、逐块事务和同一验证规则。全部三轮得到同一链尖。各轮单线程按高度送块，未计网络、输入预读与创世建库时间。此前的公网采样包含网络、下载并发和一次重启，两组数据用于定位耗时，不能相除作为加速比。[候选块与提交逻辑](../../cmd-tools/offline-verifier/src/node/store.rs)

| 秒 | 第 1 轮 | 第 2 轮 | 第 3 轮 |
|---|---:|---:|---:|
| 解码、头与交易验签、交易根 | 12.92 | 11.18 | 10.84 |
| 父子块、委员会证书及 VRF 校验 | 9.88 | 9.00 | 8.33 |
| 获取写事务、复核快照、写索引并提交 | 7.20 | 5.18 | 4.59 |
| 全流程，含其他读取与调度 | 30.66 | 25.92 | 24.27 |

中位一轮约 251 块/秒，其中写事务段约 **20%**，前两段约 **78%**。写事务段包含索引和一致性检查，不能全部记为刷盘。本段只有 203 个高度包含交易，包含创世在内的最大原始块为 7,379 字节。这解释了为什么这次结果不足以判断交易密集区、完整状态树或多客户端争用下的最优引擎。原始计时保存在本机 `target/mainnet-verified/stages.log`。

### 源码审查结论

| 优先级 | 证据与影响 | 处理方向 |
|---|---|---|
| 高，作为独立全节点时 | Rust 按父块、活动委员会、VRF 和交易根验证后即可提交。它尚未执行整块并核对执行状态根，委员会变更依赖旧委员会签署的块头。Go 账本在提交时检查检查点结果，VBFT 提案路径还可从治理状态导出新委员会。即使区块哈希一致，Rust 仍无法独立发现状态执行分歧。[Rust 提交](../../cmd-tools/offline-verifier/src/node/store.rs#L209) · [Go 检查点](../../core/store/ledgerstore/ledger_store.go#L929) · [Go 治理配置](../../consensus/vbft/service.go#L1287) | 将“证书已验证”和“状态已执行”作为不同状态；在成为共识权威前，以同一高度实现并核对执行根及治理配置。 |
| 高，历史同步可用性 | 迁移前版本在三笔 Ed25519 交易处中断，本轮已修复并复测三个窗口。创世 183 的早期换届规则已修复；其他算法及主网全历史仍未验全。[见证公钥解析](../../cmd-tools/offline-verifier/src/witness.rs#L54) | 补齐使用 Go 对照的密钥解码、验签和见证地址派生，同时保留拒绝控制和已知分歧记录。 |
| 中，资源预算 | 先并行验证候选块，再在有序提交阶段检查所属委员会。候选数有背压，未建立跨任务共享的字节及验签工作预算。REST 的十六进制响应、解析后的字符串、解码字节及交易元数据在处理过程中有重叠。当前服务及种子限于回环；小区块上的 RSS 不能作为大块时的上界。[抓取与解码](../../cmd-tools/offline-verifier/src/node/http.rs#L123) · [头验签](../../cmd-tools/offline-verifier/src/main.rs#L296) | 保留按高度提交，另以在途字节限额和廉价结构检查限定预验证成本。提前检查委员会时需以已确认的父配置为准，覆盖乱序到达的换届块与后继块。 |
| 中，服务响应与锁竞争 | HTTP 分发循环内同步处理提交请求。交易池已有限额，但每次插入新交易会在写事务内统计全池条数和字节数；现场只读 `EXPLAIN QUERY PLAN` 为 `SCAN mempool`。会随池大小增加与区块写入竞争，实际 P99 尚未测量。[HTTP 分发](../../cmd-tools/offline-verifier/src/node/http.rs#L337) · [入池事务](../../cmd-tools/offline-verifier/src/node/store.rs#L324) | 若高负载复测确认争用，在同一事务维护池大小和总字节计数；将请求读取与验签移入有界工作队列，保留入池前的高度复核。 |
| 性能，串行验证 | 每块从库读取整个父块、重新反序列化活动配置并解析成员公钥，然后串行校验 VRF。写锁已在这段计算前释放，成本仍位于按高度推进的路径。[父块读取](../../cmd-tools/offline-verifier/src/node/store.rs#L184) · [委员会与 VRF](../../cmd-tools/offline-verifier/src/node/vbft.rs#L198) | 优先验证能否缓存已提交的父头及解析后的委员会，按配置块身份失效。换届事务提交成功后才发布新缓存；发生并发写入时仍以库内快照为准。 |

Rust release 单测 9 项通过；节点换届与回滚等集成测试通过；`cargo clippy --release --locked --offline --all-targets -- -D warnings` 通过。本次审查范围为 Rust 原型的同步、存储、签名与信任边界，以及对应的 Go 规则。依赖漏洞库、断电恢复、整链执行一致性和生产流量 P99 均未验证。

### SQLite、redb 和 RocksDB 的取舍

本原型的数据形态已经接近 KV。最频繁的查询是按高度取原始区块、按交易哈希定位块内偏移，以及读取活动委员会。选择 SQLite 的价值是用一个本地文件、唯一约束和一个事务实现高度、原始块、交易索引、交易池移除及换届配置的一致提交。独立 CLI 进程也能通过数据库查询。Go 节点已有 goleveldb 封装；两种实现的协议兼容性取决于同一输入下的验证、执行及提交结果。[Rust 表结构](../../cmd-tools/offline-verifier/src/node/store.rs#L8) · [Go LevelDB 封装](../../core/store/leveldbstore/leveldb_store.go#L43)

| 引擎 | 在本项目中的用途 | 需要实测的代价 |
|---|---|---|
| SQLite | 保留为正确性及崩溃恢复基线；一次真实 SIGKILL 测试已通过。当前数据库使用 DELETE 回滚日志。 | 若改用 WAL，应保持同等持久性，测并发读写、检查点和尾延迟。切换日志模式是独立实验。[SQLite WAL](https://sqlite.org/wal.html) |
| redb | 优先对照的纯 Rust KV。写时复制 B+ 树、跨表 ACID 事务和 MVCC 读快照适合按高度单写、按哈希并发查询。 | 测大块值、随机交易索引、长读快照下的磁盘增长，以及所选版本下 CLI 与节点同时打开数据库的行为。[redb 官方说明](https://github.com/cberner/redb) |
| RocksDB | 完整状态库加入大量合约键值更新后值得对照。可在同一数据库内原子批量写入多个列族，区块哈希和交易哈希可直接用 32 字节键。 | 计入 C++ 依赖、压缩合并的写放大、峰值磁盘和 P99。普通读写打开由单进程持有，CLI 访问方式需要设计。[RocksDB 操作说明](https://github.com/facebook/rocksdb/wiki/Basic-Operations) · [调优指南](https://github.com/facebook/rocksdb/wiki/RocksDB-Tuning-Guide) |

迁移时必须保留“在同一个写事务内复核父链尖和当前委员会，再发布整块”的语义，并处理已确认交易哈希冲突。RocksDB 的 WriteBatch 保证成组写入的原子性；之前读到的值若可能被另一写者改动，还需统一写入口或使用带冲突检查的事务。比较各引擎时应固定每次提交的块数、落盘保证和缓存预算，用同一批稀疏块、密集块、委员会换届与读写混合负载比较吞吐、提交 P99、RSS、峰值磁盘和恢复后的逻辑内容。当前尚无本机 KV 对 SQLite 的同条件跑分。[RocksDB 事务](https://github.com/facebook/rocksdb/wiki/Transactions)
