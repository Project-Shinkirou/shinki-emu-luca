# 输入、证据与复查

## 样本边界

| ID | 来源与版本 | 可作静态对照 | 不能推出 |
|---|---|---|---|
| A | [Steam 3418570](https://store.steampowered.com/app/3418570/)，本机 build 26451098，PE 1.4.2.2，Steam 语言 schinese | PE 数据、资源表、脚本、字体、媒体前缀、两版核心源代码 | 未知本地补丁状态，不能推广至其他补丁或原始日版 |
| B | [LuckSystem CZ 测试数据](https://github.com/wetor/LuckSystem/tree/8146592658f61cd4016464fa67da6348c6bbc3af/czimage/testdata)，版本 8146592 | 一组原始字节与压缩字节，1,892,588 和 555,998 字节 | 没有对应程序与脚本，不能证明画面、时序或整部游戏行为 |
| C | [LB_repack PC 表](https://github.com/thedanill/LB_repack/blob/b4da9adb769f2298ba7463040322593c2e1fd4e0/steam/core/opcode_steam.txt)，仓库标注 Steam 1.2.4.0 | 107 个表项，83 个同名，12 个同序 | 只有对照表，不判为 A 的可运行变体 |
| D | [LB_repack Switch 表](https://github.com/thedanill/LB_repack/blob/b4da9adb769f2298ba7463040322593c2e1fd4e0/switch/core/opcode_switch.txt)，仓库标注 1.0.0 | 132 个表项，112 个同名，28 个同序 | 缺少同版原程序与同样语义的控制流证据 |
| E | [Key 公告](https://www.bilibili.com/opus/1107905714043486208) 关联的[官方补丁](https://va-trialdist.azureedge.net/key/summer_rb/index.html)，2.4.2.3 | 校验程序、脚本包、参数包和说明文件的 ZIP 校验值。其余三个图像覆盖包仅读取压缩流起始部分并核对包索引 | 未安装补丁，未取影片及整套图像，不作为运行验证。详见[后续核查](public-research.md) |

C、D 的版本说明见[该仓库说明](https://github.com/thedanill/LB_repack/blob/b4da9adb769f2298ba7463040322593c2e1fd4e0/README_en.md)。[LucaKit 的独立解释器](https://github.com/OWCramer/LucaKit/blob/876b71eabcdf62a54206acd51e2181d28b6a82ba/Sources/LucaKit/LucaPlayer.swift)只用来交叉查看表达式、DRAW 和地图控制流的解释。外部解释器与反编译工具的行为不能替代原机。未将外部实现、游戏数据或台词写入本报告。

本机另外两份同名发行线样本的程序和脚本是 SiglusEngine 与 Scene.pck。另两份只有文件名相似的包以 KCAP 开头。均未并入本组。

### 跨样本分派编号

| 指令或资源 | A | B | C | D | 结论 |
|---|---:|---:|---:|---:|---|
| EQU | 0 | — | 0 | 0 | 序号相同，仍需单独核对立即数、目标和有符号规则 |
| GOTO | 15 | — | 14 | 15 | 不能共享固定数字 |
| FARCALL | 22 | — | 21 | 22 | 入口偏移和返回帧要按版本判定 |
| MESSAGE | 36 | — | 31 | 35 | A 有三种语言槽，不能仅按表名复用布局 |
| SELECT | 40 | — | 33 | 38 | 条件隐藏、标签编码与回写尚不能跨版确认 |
| BGM | 107 | — | 78 | 99 | 字段布局和循环语义未证 |
| MOVIE | 119 | — | 85 | 109 | 容器相同不能证明播放时机相同 |
| TASK | 124 | — | 90 | 114 | 需要核对每个包自己的任务表和参数 |
| BATTLE | — | — | 92 | 120 | A 的相同数字分别是 CUSTOMMOVE 与 SETCGFLAG |
| CZ2 | 有 | 有压缩块资料 | 未核 | 未核 | 严格区分格式样本与可执行样本 |

### 输入身份

| 项目 | SHA-256 |
|---|---|
| A 原始 PE | `d2f17f44ba1fce17d5157302c247a540d52da94f8f3ae173789cac12ee6b44dc` |
| A SCRIPT.PAK | `09b4feaac95fd304cc3c618c69909e455e16d4c011f87d382cc4d23812b655e5` |
| A PARAM.PAK | `6fdcec347f2031afff3bcf0cec1d698f6c612ee63431cb34f0c431a8d7e3c7e4` |
| B 原始块 | `ce4bd650de3dad5762279de6a43f21518de42fd13cef80a5174d8ef7d7b4866d` |
| B 压缩块 | `2b12a00e7329febfb130592b65ed1cca09d3568730a123b24d1a303e64bf80c6` |
| A0 源码指纹 | `41ef19de6c5116fa8dd6050433ee41a920f166319fb07cd95f6876a5ecf594bf` |
| A1 源码指纹 | `d398b54331c17b3cc29e4824eb9a32ca4830e944d04660c7ad70bd489cdce2d5` |

A0 是 Hacinsl 的 [8b331ad](https://github.com/Project-Shinkirou/shinki-emu-luca/commit/8b331ad22af279954550db1e738002cbf5532566)。A1 是其上未提交的本地候选。源码指纹将两包 Rust 源、Cargo 清单、锁文件、核心描述与可选 Assets/Profiles.json 按相对路径排序，统一为 LF 后按 [digest_sources](static_inventory.py) 计算。它不是构建物摘要。关联的 Manager 源码版本为 [4f4cf2a](https://github.com/Project-Shinkirou/ShinkiEMU/commit/4f4cf2afeaa3ca0830c6727da55c9ea69a313886)。

## IDA 静态定位

PE32+ 映像基址 0x140000000。地址采用 VA。表中只能证明只读数据存在、可交叉引用或着色器算术结构。Steam 样本的代码段没有提供可可靠归因的原生处理函数，既有注释中记载的绝对函数地址没有按本版重新证实。未对其进行保护绕过，也没有以动态跟踪补证。

| VA 或区域 | 事实 | 尚缺证据 |
|---|---|---|
| 0x1407193c0 | 137 个连续 64 位助记符指针。与静态扫描器逐项一致 | 不能据此证明存在 137 个独立处理函数 |
| 0x140743208、0x140743248、0x140743458 | 两个包文件名和 LUCA System 标识 | 版本选择、挂载和回退顺序 |
| 0x1407432c8 至 0x1407432e0 | 变量规模、变量名与字符串名相关表标识 | 初始化、银行划分和序列化职责 |
| 0x1407489c0、0x1407494a8、0x14074b3d0 至 0x14074b400 | 已读、任务、文本、振动和裁剪表标识 | 加载顺序、生命周期和失败分支 |
| 0x140753318 至 0x1407534d0 | 常规 UI 和脚本任务名 | 宿主启动顺序、创建条件与计时 |
| 0x140754d60 至 0x140755730 | 与脚本表达式匹配的名字及邻近候选 | 函数实体、参数契约、返回与副作用 |
| 0x140755cb8、0x140768750、0x140881288 | 地图选择任务名、调试字符串和 RTTI | 关卡准入、交互状态机和真实时序 |
| 0x14075ee60 | 与 S6 对应的场景入口字符串 | 原版对这个入口和其他启动分支的选择 |
| 0x1407b92e0 | 连续的地图图标资源号候选，共 36 个 | 行列坐标和条件锁定，候选草稿未纳入 A1 |
| 0x14074ff18、0x14074ff50 | 循环起点、终点键名 | 末帧是否包含、负一如何处理 |
| 0x141d11040、0x141d57840 | 两个 PE 内嵌包，见[资源页](resources.md) | 平台渲染路径与磁盘覆盖优先级 |

## IDA 批注

本机副本数据库含 340 个已回读的分析批注。137 个 OP 标注助记符指针，111 个对应任务名，72 个 FN 标注表达式名称区，20 个标注包、变量表、地图、入口和着色器。批注只描述静态观察，不认定对应处理函数。独立证据包中的 ida-anchors.tsv 记录相同的 VA 和说明。数据库包含原始二进制资料，只留在本地，没有放进证据包或版本库。

## 复查方式

[static_inventory.py](static_inventory.py) 使用 Python 标准库，只读取 PE 的数据、PAK 索引、指令字节与可选资源头。它不会执行游戏、装载核心、推进 VM、播放音频或打开存档。输出目录须另建于样本树外。脚本针对 A 的 PE32+、命名 PAK 和三语操作数布局，其他版本需要先核实布局。

```sh
python -B docs/coverage/static_inventory.py "<PE>" "<SCRIPT.PAK>" --root-slot 6 --producer . --assets "<files>" --snapshot-rules --out "<new-audit-dir>"
```

- `inventory.json` 按保守图、声明和补集清点指令，并提供返回约束与源码删边模型。
- `scripts.tsv` 给出 421 个流的静态计数，`widths.tsv` 和 `cases.tsv` 给出长度与语义判别组。
- `edges.tsv` 记录 13,267 条转移边及条件顺行边。调用延续另在图求解中处理。
- `selectors.tsv`、`maps.tsv`、`tasks.tsv` 和 `calls.tsv` 可复核选择、地图、任务及表达式引用。
- `assets.json` 只包含磁盘资源统计与例外项。未包含 IDA 人工辨认的内嵌包。
- `review.tsv` 列出两个版本的固定人工规则命中原因。只对这两个源码指纹和本版样本适用。扫描器不自动分析新版本的 Rust 语义。

A0 和 A1 的删边策略及缺口规则是人工从源文件提取的有限假设。复查时先比对摘要、版本和目标方法。不同静态算法共享相同的字节码分界，结果一致只证明图处理一致。历史探测器、旧版注释和运行日志没有提升原版验证状态。
