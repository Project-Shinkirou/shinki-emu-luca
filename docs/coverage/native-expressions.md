# 表达式里的原生调用

IDA 对 PE 的 0x140754d60 至 0x140755730 做 UTF-8 NUL 字符串提取。72 个候选名中，62 个与脚本 @ 标识符精确一致。有 14 个名字含非 ASCII 字符。字符串相邻不证明注册顺序或实现地址。未见直接代码引用时不推断 handler。首轮 ASCII 扫描遗漏日文并把不同名称截断为同一前缀，作废旧计数。

检查 EQU、EQUN、ADD、SUB 的表达式字段，IFN、IFY 的条件及 FARCALL 额外参数。只计算明确的表达式槽。说话人文本和其他正文里的 @ 不算。bare 表示名称后没有圆括号，arity-N 表示观察到的实参数。该词法统计不递归执行任何函数。

全包 576 次词法引用分布在 463 条不同指令中，其中 199 条 EQU、261 条 IFN、3 条 IFY。入口图包含 59 个名字、485 次引用、372 条指令，108 条 EQU 和全部 264 条条件。一个表达式最多出现 6 个调用，所以不能把引用次数当作分支数。

A0 的 367 条内联 EQU 均没有末尾偏移，包括全部 199 个带调用的赋值点。A1 的 [assignment_expression](../../Source/Families/shinki-emu-luca/src/vm/state.rs#L1279) 特判三条顶层 math.rand，其余 61 名没有对应的原生函数实现。[atom](../../Source/Families/shinki-emu-luca/src/vm/state.rs#L2380) 遇到 @ 返回未决，[parse_action](../../Source/Families/shinki-emu-luca/src/vm/exec.rs#L1774) 对无法求值的条件累计计数后继续下一条。[evaluate_condition](../../Source/Families/shinki-emu-luca/src/text/markup.rs#L83) 对未决或错误的文本条件则返回 true。二者语义不同。

A1 缺口为 573 次原生引用，分布在 196 个赋值点和 264 个条件点。入口图为 482 次引用，分布在 105 个赋值点和同样 264 个条件点。目标变量为 0 不能证明调用无副作用，例如登记与清除操作。原生随机数生成器也没有等价证明。

U 为 Unknown，语义或适用性未知。A 为 Analyzed，静态证据已能界定操作，运行路径缺失。P 为 Partial，已有部分逻辑。I 为 Implemented，列明的局部操作已实现，原版等价仍待证明。F 为 Failed，已找到静态反例。V 为 Passed，需有完整的原版行为证据。本审计没有 V。

| 范围 | N | U | A | P | I | F | V |
|---|---|---|---|---|---|---|---|
| A0 有引用名称 | 62 | 25 | 0 | 0 | 0 | 37 | 0 |
| A1 有引用名称 | 62 | 61 | 0 | 1 | 0 | 0 | 0 |
| A1 语法组 | 65 | 64 | 0 | 1 | 0 | 0 | 0 |

| ID | 名称 | PE地址 | 全包 | 入口 | 载体 | 语法 | 首个定位 | A0 | A1 | 证据限制 |
|---|---|---|---|---|---|---|---|---|---|---|
| FN01 | get_sfight_character_ranking | 0x140754d60 | 0 | 0 | — | — | — | U | U | 相邻名称，未确认可调用。 |
| FN02 | math.rand | 0x140754d80 | 3 | 3 | EQU×3 | arity-2 | S256 + 0x18 | F | P | A0 缺偏移读失败。A1 仅处理顶层赋值，随机序列与范围端点未证。 |
| FN03 | ランキングに参戦している | 0x140754d90 | 1 | 1 | IFN×1 | arity-1 | S2 + 0xcee8 | U | U | 条件未解，缺少原生查询结果。 |
| FN04 | get_sfight_character_ranking_id | 0x140754db8 | 0 | 0 | — | — | — | U | U | 相邻名称，未确认可调用。 |
| FN05 | 島モンの所持数 | 0x140754dd8 | 6 | 6 | IFN×6 | bare | S278 + 0x87f6 | U | U | 条件未解，缺少原生查询结果。 |
| FN06 | has_shimamon | 0x140754df0 | 24 | 24 | IFN×24 | arity-1 | S278 + 0x141aa | U | U | 条件未解，缺少原生查询结果。 |
| FN07 | 対戦回数 | 0x140754e00 | 30 | 30 | IFN×30 | arity-1 | S279 + 0x22 | U | U | 条件未解，缺少原生查询结果。 |
| FN08 | 島モン希少種の所持数 | 0x140754e10 | 0 | 0 | — | — | — | U | U | 相邻名称，未确认可调用。 |
| FN09 | 敗北回数 | 0x140754e30 | 0 | 0 | — | — | — | U | U | 相邻名称，未确认可调用。 |
| FN10 | 勝利回数 | 0x140754e40 | 124 | 124 | IFN×124 | arity-1 | S279 + 0x23e7c | U | U | 条件未解，缺少原生查询结果。 |
| FN11 | エサを過去に手に入れたことがある | 0x140754e50 | 4 | 4 | IFN×4 | arity-1 | S96 + 0x612a | U | U | 条件未解，缺少原生查询结果。 |
| FN12 | エサを所持している | 0x140754e88 | 28 | 28 | IFN×28 | arity-1 | S17 + 0x5908 | U | U | 条件未解，缺少原生查询结果。 |
| FN13 | get_enemy_id | 0x140754ea8 | 2 | 2 | EQU×2 | bare | S2 + 0xcf20 | F | U | A0 缺偏移读失败。A1 不求值也不执行副作用。 |
| FN14 | check_capture_spot_feed_settings | 0x140754eb8 | 1 | 1 | IFN×1 | bare | S278 + 0x24cea | U | U | 条件未解，缺少原生查询结果。 |
| FN15 | get_db_map_bg_file | 0x140754ee0 | 0 | 0 | — | — | — | U | U | 相邻名称，未确认可调用。 |
| FN16 | get_db_character_battle_place | 0x140754ef8 | 2 | 2 | EQU×2 | arity-1 | S2 + 0xcf20 | F | U | A0 缺偏移读失败。A1 不求值也不执行副作用。 |
| FN17 | table_tennis_play_mode | 0x140754f18 | 3 | 3 | IFN×3 | bare | S280 + 0x27de | U | U | 条件未解，缺少原生查询结果。 |
| FN18 | 称号を獲得したことがある | 0x140754f30 | 42 | 42 | IFN×42 | arity-1 | S268 + 0x254e | U | U | 条件未解，缺少原生查询结果。 |
| FN19 | 天善と卓球をした回数 | 0x140754f58 | 3 | 3 | IFN×3 | bare | S280 + 0x403e | U | U | 条件未解，缺少原生查询结果。 |
| FN20 | get_table_tennis_score | 0x140754f78 | 6 | 6 | IFN×6 | bare | S280 + 0x2808 | U | U | 条件未解，缺少原生查询结果。 |
| FN21 | 自分のランキング | 0x140754f90 | 3 | 3 | IFN×3 | bare | S278 + 0x25202 | U | U | 条件未解，缺少原生查询结果。 |
| FN22 | get_feed_setting_max | 0x140754fb0 | 3 | 3 | IFN×3 | bare | S278 + 0x25202 | U | U | 条件未解，缺少原生查询结果。 |
| FN23 | get_capture_feed_id | 0x140754fc8 | 0 | 0 | — | — | — | U | U | 相邻名称，未确认可调用。 |
| FN24 | プレイヤーのデッキにセットしている | 0x140754fe0 | 1 | 1 | IFN×1 | arity-1 | S278 + 0x24880 | U | U | 条件未解，缺少原生查询结果。 |
| FN25 | add_shimamon | 0x140755018 | 1 | 1 | EQU×1 | arity-1 | S278 + 0x17eaa | F | U | A0 缺偏移读失败。A1 不求值也不执行副作用。 |
| FN26 | 捕獲した島モン | 0x140755028 | 0 | 0 | — | — | — | U | U | 相邻名称，未确认可调用。 |
| FN27 | debug_setrank | 0x140755040 | 53 | 0 | EQU×53 | arity-1 | S1 + 0x2ab8 | F | U | A0 缺偏移读失败。A1 不求值也不执行副作用。 |
| FN28 | キャラクターのデッキを変更する | 0x140755050 | 1 | 1 | EQU×1 | arity-3 | S278 + 0xe41c | F | U | A0 缺偏移读失败。A1 不求值也不执行副作用。 |
| FN29 | mng_rand_update | 0x140755080 | 1 | 0 | EQU×1 | bare | S1 + 0xd01a | F | U | A0 缺偏移读失败。A1 不求值也不执行副作用。 |
| FN30 | debug_setchrrank | 0x140755090 | 36 | 0 | EQU×36 | arity-2 | S1 + 0x16eb4 | F | U | A0 缺偏移读失败。A1 不求值也不执行副作用。 |
| FN31 | rescine_syougou | 0x1407550a8 | 1 | 1 | EQU×1 | arity-0 | S4 + 0x38 | F | U | A0 缺偏移读失败。A1 不求值也不执行副作用。 |
| FN32 | set_syougou | 0x1407550b8 | 1 | 1 | EQU×1 | arity-0 | S4 + 0x18 | F | U | A0 缺偏移读失败。A1 不求值也不执行副作用。 |
| FN33 | RB_卓球_パートナー | 0x1407550c8 | 24 | 24 | EQU×5/IFN×19 | bare | S414 + 0x4a22 | F | U | 赋值与条件均使用，返回、写回和短路未闭合。 |
| FN34 | init_RB_table_tennis_global_user_data | 0x1407550e8 | 2 | 1 | EQU×2 | arity-0 | S1 + 0x17f0c | F | U | A0 缺偏移读失败。A1 不求值也不执行副作用。 |
| FN35 | RB_卓球_羽依里の装備が天善固有装備かどうか | 0x140755110 | 1 | 1 | IFN×1 | bare | S414 + 0x43e2c | U | U | 条件未解，缺少原生查询结果。 |
| FN36 | RB_卓球_キャラクターとの対戦回数 | 0x140755150 | 1 | 1 | IFN×1 | arity-1 | S414 + 0x43e2c | U | U | 条件未解，缺少原生查询结果。 |
| FN37 | set_RB_table_tennis_player_id | 0x140755180 | 12 | 12 | EQU×12 | arity-3 | S415 + 0x3c | F | U | A0 缺偏移读失败。A1 不求值也不执行副作用。 |
| FN38 | get_RB_table_tennis_player_id | 0x1407551a0 | 31 | 31 | EQU×17/IFN×14 | arity-2 | S414 + 0x1fb38 | F | U | 赋值与条件均使用，返回、写回和短路未闭合。 |
| FN39 | get_RB_table_tennis_game_place | 0x1407551c0 | 12 | 12 | IFN×12 | bare | S415 + 0x1c52 | U | U | 条件未解，缺少原生查询结果。 |
| FN40 | get_RB_table_tennis_free_match_release_character_num | 0x1407551e0 | 28 | 28 | IFN×28 | bare | S414 + 0x1fbea | U | U | 条件未解，缺少原生查询结果。 |
| FN41 | set_RB_table_tennis_player_entry_type | 0x140755218 | 7 | 7 | EQU×7 | arity-3 | S414 + 0xf668 | F | U | A0 缺偏移读失败。A1 不求值也不执行副作用。 |
| FN42 | is_RB_table_tennis_boss_battle | 0x140755240 | 1 | 1 | IFN×1 | bare | S415 + 0x1bcc | U | U | 条件未解，缺少原生查询结果。 |
| FN43 | create_RB_table_tennis_team_set | 0x140755260 | 1 | 1 | EQU×1 | arity-0 | S415 + 0x470 | F | U | A0 缺偏移读失败。A1 不求值也不执行副作用。 |
| FN44 | get_RB_table_tennis_character_scenario_label | 0x140755280 | 8 | 8 | EQU×8 | arity-2 | S415 + 0x532 | F | U | A0 缺偏移读失败。A1 不求值也不执行副作用。 |
| FN45 | create_RB_table_tennis_tournament_list | 0x1407552b0 | 1 | 1 | EQU×1 | arity-0 | S415 + 0x4cc | F | U | A0 缺偏移读失败。A1 不求值也不执行副作用。 |
| FN46 | init_RB_table_tennis_tournament | 0x1407552d8 | 1 | 1 | EQU×1 | arity-0 | S415 + 0x49e | F | U | A0 缺偏移读失败。A1 不求值也不执行副作用。 |
| FN47 | is_RB_table_tennis_progress_winner_character | 0x1407552f8 | 1 | 1 | IFN×1 | bare | S415 + 0x260 | U | U | 条件未解，缺少原生查询结果。 |
| FN48 | set_RB_table_tennis_game_place | 0x140755328 | 5 | 5 | EQU×5 | arity-1 | S415 + 0x154 | F | U | A0 缺偏移读失败。A1 不求值也不执行副作用。 |
| FN49 | get_RB_table_tennis_tournament_state | 0x140755348 | 3 | 3 | IFY×3 | bare | S415 + 0x1410 | U | U | 条件未解，缺少原生查询结果。 |
| FN50 | add_RB_table_tennis_progress_winner_character_list | 0x140755370 | 0 | 0 | — | — | — | U | U | 相邻名称，未确认可调用。 |
| FN51 | get_RB_table_tennis_tournament4_enemy_team_id | 0x1407553a8 | 1 | 1 | EQU×1 | bare | S415 + 0x8a2 | F | U | A0 缺偏移读失败。A1 不求值也不执行副作用。 |
| FN52 | get_RB_table_tennis_tournament8_enemy_team_id | 0x1407553d8 | 1 | 1 | EQU×1 | bare | S415 + 0x580 | F | U | A0 缺偏移读失败。A1 不求值也不执行副作用。 |
| FN53 | get_RB_table_tennis_winner_team_type | 0x140755408 | 8 | 8 | EQU×2/IFN×6 | bare | S415 + 0x7c6 | F | U | 赋值与条件均使用，返回、写回和短路未闭合。 |
| FN54 | get_RB_table_tennis_tournament2_enemy_team_id | 0x140755430 | 1 | 1 | EQU×1 | bare | S415 + 0xb04 | F | U | A0 缺偏移读失败。A1 不求值也不执行副作用。 |
| FN55 | advance_RB_table_tennis_tournament_list | 0x140755460 | 1 | 1 | EQU×1 | arity-1 | S415 + 0x53de | F | U | A0 缺偏移读失败。A1 不求值也不执行副作用。 |
| FN56 | set_RB_table_tennis_winner_team_type | 0x140755488 | 0 | 0 | — | — | — | U | U | 相邻名称，未确认可调用。 |
| FN57 | restart_RB_table_tennis_tournament_state | 0x1407554b0 | 1 | 1 | EQU×1 | arity-0 | S415 + 0x13da | F | U | A0 缺偏移读失败。A1 不求值也不执行副作用。 |
| FN58 | restart_RB_table_tennis_playlog_index | 0x1407554e0 | 3 | 3 | EQU×3 | arity-0 | S415 + 0x13a6 | F | U | A0 缺偏移读失败。A1 不求值也不执行副作用。 |
| FN59 | get_RB_table_tennis_game_match | 0x140755508 | 2 | 2 | IFN×2 | bare | S415 + 0x161a | U | U | 条件未解，缺少原生查询结果。 |
| FN60 | get_RB_table_tennis_game_mode | 0x140755528 | 2 | 2 | IFN×2 | bare | S415 + 0x1654 | U | U | 条件未解，缺少原生查询结果。 |
| FN61 | get_RB_table_tennis_character_place | 0x140755548 | 1 | 1 | EQU×1 | arity-1 | S415 + 0x11e | F | U | A0 缺偏移读失败。A1 不求值也不执行副作用。 |
| FN62 | get_RB_table_tennis_character_battle_count | 0x140755570 | 1 | 1 | IFN×1 | arity-1 | S415 + 0x1684 | U | U | 条件未解，缺少原生查询结果。 |
| FN63 | get_RB_table_tennis_team_set_character_id1 | 0x1407555a0 | 5 | 5 | EQU×5 | arity-1 | S415 + 0x5fa | F | U | A0 缺偏移读失败。A1 不求值也不执行副作用。 |
| FN64 | CS_set_RB_table_tennis_team_name | 0x1407555d0 | 7 | 7 | EQU×7 | arity-1 | S415 + 0x6da | F | U | A0 缺偏移读失败。A1 不求值也不执行副作用。 |
| FN65 | set_RB_table_tennis_tournament_enemy_team_id | 0x1407555f8 | 5 | 5 | EQU×5 | arity-1 | S415 + 0x5ba | F | U | A0 缺偏移读失败。A1 不求值也不执行副作用。 |
| FN66 | get_RB_table_tennis_team_set_character_id2 | 0x140755628 | 5 | 5 | EQU×5 | arity-1 | S415 + 0x66a | F | U | A0 缺偏移读失败。A1 不求值也不执行副作用。 |
| FN67 | init_RB_table_tennis_local_user_data | 0x140755658 | 1 | 1 | EQU×1 | arity-0 | S414 + 0xf6a0 | F | U | A0 缺偏移读失败。A1 不求值也不执行副作用。 |
| FN68 | on_RB_table_tennis_story_flag | 0x140755680 | 5 | 5 | EQU×5 | arity-1 | S414 + 0xf716 | F | U | A0 缺偏移读失败。A1 不求值也不执行副作用。 |
| FN69 | is_RB_table_tennis_free_match_release | 0x1407556a0 | 0 | 0 | — | — | — | U | U | 相邻名称，未确认可调用。 |
| FN70 | register_db_RB_table_tennis_skill_shot_param | 0x1407556c8 | 1 | 1 | EQU×1 | arity-0 | S414 + 0xf6d2 | F | U | A0 缺偏移读失败。A1 不求值也不执行副作用。 |
| FN71 | GetShimponChrDress | 0x1407556f8 | 1 | 1 | EQU×1 | arity-1 | S414 + 0x58c6e | F | U | A0 缺偏移读失败。A1 不求值也不执行副作用。 |
| FN72 | check_RB_table_tennis_record | 0x140755710 | 5 | 5 | EQU×5 | arity-0 | S415 + 0xcba | F | U | A0 缺偏移读失败。A1 不求值也不执行副作用。 |

## 按载体与参数数量分组

| ID | 名称 | 载体 | 语法 | 全包 | 入口 | 首个定位 | A0 | A1 |
|---|---|---|---|---|---|---|---|---|
| FN02.EQU.arity-2 | math.rand | EQU | arity-2 | 3 | 3 | S256 + 0x18 | F | P |
| FN03.IFN.arity-1 | ランキングに参戦している | IFN | arity-1 | 1 | 1 | S2 + 0xcee8 | U | U |
| FN05.IFN.bare | 島モンの所持数 | IFN | bare | 6 | 6 | S278 + 0x87f6 | U | U |
| FN06.IFN.arity-1 | has_shimamon | IFN | arity-1 | 24 | 24 | S278 + 0x141aa | U | U |
| FN07.IFN.arity-1 | 対戦回数 | IFN | arity-1 | 30 | 30 | S279 + 0x22 | U | U |
| FN10.IFN.arity-1 | 勝利回数 | IFN | arity-1 | 124 | 124 | S279 + 0x23e7c | U | U |
| FN11.IFN.arity-1 | エサを過去に手に入れたことがある | IFN | arity-1 | 4 | 4 | S96 + 0x612a | U | U |
| FN12.IFN.arity-1 | エサを所持している | IFN | arity-1 | 28 | 28 | S17 + 0x5908 | U | U |
| FN13.EQU.bare | get_enemy_id | EQU | bare | 2 | 2 | S2 + 0xcf20 | F | U |
| FN14.IFN.bare | check_capture_spot_feed_settings | IFN | bare | 1 | 1 | S278 + 0x24cea | U | U |
| FN16.EQU.arity-1 | get_db_character_battle_place | EQU | arity-1 | 2 | 2 | S2 + 0xcf20 | F | U |
| FN17.IFN.bare | table_tennis_play_mode | IFN | bare | 3 | 3 | S280 + 0x27de | U | U |
| FN18.IFN.arity-1 | 称号を獲得したことがある | IFN | arity-1 | 42 | 42 | S268 + 0x254e | U | U |
| FN19.IFN.bare | 天善と卓球をした回数 | IFN | bare | 3 | 3 | S280 + 0x403e | U | U |
| FN20.IFN.bare | get_table_tennis_score | IFN | bare | 6 | 6 | S280 + 0x2808 | U | U |
| FN21.IFN.bare | 自分のランキング | IFN | bare | 3 | 3 | S278 + 0x25202 | U | U |
| FN22.IFN.bare | get_feed_setting_max | IFN | bare | 3 | 3 | S278 + 0x25202 | U | U |
| FN24.IFN.arity-1 | プレイヤーのデッキにセットしている | IFN | arity-1 | 1 | 1 | S278 + 0x24880 | U | U |
| FN25.EQU.arity-1 | add_shimamon | EQU | arity-1 | 1 | 1 | S278 + 0x17eaa | F | U |
| FN27.EQU.arity-1 | debug_setrank | EQU | arity-1 | 53 | 0 | S1 + 0x2ab8 | F | U |
| FN28.EQU.arity-3 | キャラクターのデッキを変更する | EQU | arity-3 | 1 | 1 | S278 + 0xe41c | F | U |
| FN29.EQU.bare | mng_rand_update | EQU | bare | 1 | 0 | S1 + 0xd01a | F | U |
| FN30.EQU.arity-2 | debug_setchrrank | EQU | arity-2 | 36 | 0 | S1 + 0x16eb4 | F | U |
| FN31.EQU.arity-0 | rescine_syougou | EQU | arity-0 | 1 | 1 | S4 + 0x38 | F | U |
| FN32.EQU.arity-0 | set_syougou | EQU | arity-0 | 1 | 1 | S4 + 0x18 | F | U |
| FN33.EQU.bare | RB_卓球_パートナー | EQU | bare | 5 | 5 | S415 + 0x50c | F | U |
| FN33.IFN.bare | RB_卓球_パートナー | IFN | bare | 19 | 19 | S414 + 0x4a22 | U | U |
| FN34.EQU.arity-0 | init_RB_table_tennis_global_user_data | EQU | arity-0 | 2 | 1 | S1 + 0x17f0c | F | U |
| FN35.IFN.bare | RB_卓球_羽依里の装備が天善固有装備かどうか | IFN | bare | 1 | 1 | S414 + 0x43e2c | U | U |
| FN36.IFN.arity-1 | RB_卓球_キャラクターとの対戦回数 | IFN | arity-1 | 1 | 1 | S414 + 0x43e2c | U | U |
| FN37.EQU.arity-3 | set_RB_table_tennis_player_id | EQU | arity-3 | 12 | 12 | S415 + 0x3c | F | U |
| FN38.EQU.arity-2 | get_RB_table_tennis_player_id | EQU | arity-2 | 17 | 17 | S414 + 0x1fb76 | F | U |
| FN38.IFN.arity-2 | get_RB_table_tennis_player_id | IFN | arity-2 | 14 | 14 | S414 + 0x1fb38 | U | U |
| FN39.IFN.bare | get_RB_table_tennis_game_place | IFN | bare | 12 | 12 | S415 + 0x1c52 | U | U |
| FN40.IFN.bare | get_RB_table_tennis_free_match_release_character_num | IFN | bare | 28 | 28 | S414 + 0x1fbea | U | U |
| FN41.EQU.arity-3 | set_RB_table_tennis_player_entry_type | EQU | arity-3 | 7 | 7 | S414 + 0xf668 | F | U |
| FN42.IFN.bare | is_RB_table_tennis_boss_battle | IFN | bare | 1 | 1 | S415 + 0x1bcc | U | U |
| FN43.EQU.arity-0 | create_RB_table_tennis_team_set | EQU | arity-0 | 1 | 1 | S415 + 0x470 | F | U |
| FN44.EQU.arity-2 | get_RB_table_tennis_character_scenario_label | EQU | arity-2 | 8 | 8 | S415 + 0x532 | F | U |
| FN45.EQU.arity-0 | create_RB_table_tennis_tournament_list | EQU | arity-0 | 1 | 1 | S415 + 0x4cc | F | U |
| FN46.EQU.arity-0 | init_RB_table_tennis_tournament | EQU | arity-0 | 1 | 1 | S415 + 0x49e | F | U |
| FN47.IFN.bare | is_RB_table_tennis_progress_winner_character | IFN | bare | 1 | 1 | S415 + 0x260 | U | U |
| FN48.EQU.arity-1 | set_RB_table_tennis_game_place | EQU | arity-1 | 5 | 5 | S415 + 0x154 | F | U |
| FN49.IFY.bare | get_RB_table_tennis_tournament_state | IFY | bare | 3 | 3 | S415 + 0x1410 | U | U |
| FN51.EQU.bare | get_RB_table_tennis_tournament4_enemy_team_id | EQU | bare | 1 | 1 | S415 + 0x8a2 | F | U |
| FN52.EQU.bare | get_RB_table_tennis_tournament8_enemy_team_id | EQU | bare | 1 | 1 | S415 + 0x580 | F | U |
| FN53.EQU.bare | get_RB_table_tennis_winner_team_type | EQU | bare | 2 | 2 | S415 + 0x1b16 | F | U |
| FN53.IFN.bare | get_RB_table_tennis_winner_team_type | IFN | bare | 6 | 6 | S415 + 0x7c6 | U | U |
| FN54.EQU.bare | get_RB_table_tennis_tournament2_enemy_team_id | EQU | bare | 1 | 1 | S415 + 0xb04 | F | U |
| FN55.EQU.arity-1 | advance_RB_table_tennis_tournament_list | EQU | arity-1 | 1 | 1 | S415 + 0x53de | F | U |
| FN57.EQU.arity-0 | restart_RB_table_tennis_tournament_state | EQU | arity-0 | 1 | 1 | S415 + 0x13da | F | U |
| FN58.EQU.arity-0 | restart_RB_table_tennis_playlog_index | EQU | arity-0 | 3 | 3 | S415 + 0x13a6 | F | U |
| FN59.IFN.bare | get_RB_table_tennis_game_match | IFN | bare | 2 | 2 | S415 + 0x161a | U | U |
| FN60.IFN.bare | get_RB_table_tennis_game_mode | IFN | bare | 2 | 2 | S415 + 0x1654 | U | U |
| FN61.EQU.arity-1 | get_RB_table_tennis_character_place | EQU | arity-1 | 1 | 1 | S415 + 0x11e | F | U |
| FN62.IFN.arity-1 | get_RB_table_tennis_character_battle_count | IFN | arity-1 | 1 | 1 | S415 + 0x1684 | U | U |
| FN63.EQU.arity-1 | get_RB_table_tennis_team_set_character_id1 | EQU | arity-1 | 5 | 5 | S415 + 0x5fa | F | U |
| FN64.EQU.arity-1 | CS_set_RB_table_tennis_team_name | EQU | arity-1 | 7 | 7 | S415 + 0x6da | F | U |
| FN65.EQU.arity-1 | set_RB_table_tennis_tournament_enemy_team_id | EQU | arity-1 | 5 | 5 | S415 + 0x5ba | F | U |
| FN66.EQU.arity-1 | get_RB_table_tennis_team_set_character_id2 | EQU | arity-1 | 5 | 5 | S415 + 0x66a | F | U |
| FN67.EQU.arity-0 | init_RB_table_tennis_local_user_data | EQU | arity-0 | 1 | 1 | S414 + 0xf6a0 | F | U |
| FN68.EQU.arity-1 | on_RB_table_tennis_story_flag | EQU | arity-1 | 5 | 5 | S414 + 0xf716 | F | U |
| FN70.EQU.arity-0 | register_db_RB_table_tennis_skill_shot_param | EQU | arity-0 | 1 | 1 | S414 + 0xf6d2 | F | U |
| FN71.EQU.arity-1 | GetShimponChrDress | EQU | arity-1 | 1 | 1 | S414 + 0x58c6e | F | U |
| FN72.EQU.arity-0 | check_RB_table_tennis_record | EQU | arity-0 | 5 | 5 | S415 + 0xcba | F | U |
