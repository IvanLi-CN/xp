---
name: xp
description: 自托管 Xray 集群控制面，采用克制的运维型产品 UI。
colors:
  background: "oklch(98.5% 0.01 205)"
  foreground: "oklch(20% 0.03 240)"
  card: "oklch(100% 0 0)"
  primary: "oklch(48% 0.08 205)"
  primary-foreground: "oklch(98% 0.01 205)"
  secondary: "oklch(93% 0.04 44)"
  secondary-foreground: "oklch(25% 0.02 45)"
  muted: "oklch(95% 0.01 215)"
  muted-foreground: "oklch(45% 0.03 240)"
  accent: "oklch(96% 0.02 205)"
  accent-foreground: "oklch(24% 0.03 240)"
  border: "oklch(89% 0.01 240)"
  input: "oklch(64% 0.01 240)"
  ring: "oklch(48% 0.08 205)"
  info: "oklch(50% 0.10 230)"
  success: "oklch(69% 0.17 150)"
  success-text: "oklch(48% 0.10 150)"
  warning: "oklch(78% 0.16 85)"
  warning-text: "oklch(50% 0.10 85)"
  destructive: "oklch(50% 0.20 25)"
  dark-background: "oklch(18% 0.02 250)"
  dark-foreground: "oklch(95% 0.01 205)"
  dark-card: "oklch(22% 0.02 250)"
  dark-primary: "oklch(70% 0.18 205)"
  dark-border: "oklch(30% 0.02 250)"
  dark-input: "oklch(52% 0.02 250)"
  dark-destructive: "oklch(68% 0.18 25)"
typography:
  display:
    fontFamily: "-apple-system, BlinkMacSystemFont, \"Segoe UI\", system-ui, sans-serif"
    fontSize: "1.5rem"
    fontWeight: 600
    lineHeight: 1.2
    letterSpacing: "0"
  headline:
    fontFamily: "-apple-system, BlinkMacSystemFont, \"Segoe UI\", system-ui, sans-serif"
    fontSize: "1.25rem"
    fontWeight: 600
    lineHeight: 1.25
    letterSpacing: "0"
  title:
    fontFamily: "-apple-system, BlinkMacSystemFont, \"Segoe UI\", system-ui, sans-serif"
    fontSize: "1.125rem"
    fontWeight: 600
    lineHeight: 1
    letterSpacing: "0"
  body:
    fontFamily: "-apple-system, BlinkMacSystemFont, \"Segoe UI\", system-ui, sans-serif"
    fontSize: "0.875rem"
    fontWeight: 400
    lineHeight: 1.5
    letterSpacing: "0"
  label:
    fontFamily: "-apple-system, BlinkMacSystemFont, \"Segoe UI\", system-ui, sans-serif"
    fontSize: "0.75rem"
    fontWeight: 500
    lineHeight: 1.33
    letterSpacing: "0"
  mono:
    fontFamily: "ui-monospace, SFMono-Regular, Menlo, Monaco, Consolas, \"Liberation Mono\", monospace"
    fontSize: "0.75rem"
    fontWeight: 500
    lineHeight: 1.4
    letterSpacing: "0"
rounded:
  sm: "0.75rem"
  md: "0.875rem"
  lg: "1rem"
  xl: "1.25rem"
  full: "9999px"
spacing:
  page: "1.5rem"
  page-compact: "1rem"
  card: "1.5rem"
  card-compact: "1rem"
  table-y: "0.75rem"
  table-x: "0.75rem"
  table-compact-y: "0.5rem"
  table-compact-x: "0.625rem"
  field-gap: "0.5rem"
components:
  button-primary:
    backgroundColor: "{colors.primary}"
    textColor: "{colors.primary-foreground}"
    typography: "{typography.body}"
    rounded: "{rounded.sm}"
    padding: "0.5rem 1rem"
    height: "2.5rem"
  button-compact:
    backgroundColor: "{colors.primary}"
    textColor: "{colors.primary-foreground}"
    typography: "{typography.label}"
    rounded: "{rounded.sm}"
    padding: "0.375rem 0.75rem"
    height: "2rem"
  input-default:
    backgroundColor: "{colors.background}"
    textColor: "{colors.foreground}"
    typography: "{typography.body}"
    rounded: "{rounded.sm}"
    padding: "0.5rem 0.75rem"
    height: "2.5rem"
  badge-status:
    backgroundColor: "{colors.accent}"
    textColor: "{colors.accent-foreground}"
    typography: "{typography.label}"
    rounded: "{rounded.xl}"
    padding: "0.125rem 0.625rem"
  table-shell:
    backgroundColor: "{colors.card}"
    textColor: "{colors.foreground}"
    typography: "{typography.body}"
    rounded: "{rounded.lg}"
---

# Design System: xp

## Overview

**创意北极星：「安静的控制室」**

xp 应该像一个紧凑的控制室，服务一位谨慎的维护者：状态始终可见，操作靠近被操作资源，集群异常时界面仍保持镇定。这个系统使用熟悉的产品 UI 模式，因为用户来到这里是为了管理 nodes、endpoints、users、quotas、subscriptions 和 runtime configuration，而不是欣赏品牌页面。

具体使用场景是：自托管维护者在维护窗口里用笔记本或 27 英寸显示器检查集群，有时是在深夜，旁边开着日志，容忍视觉噪音的空间很小。这个场景同时支持 `xp-light` 的日常工作和 `xp-dark` 的暗光维护；两套主题都不是装饰。

视觉系统拒绝赛博扮相、霓虹黑客感、终端雨、电路装饰、hero metrics、装饰渐变和重复的同质卡片网格。它偏向高密度表格、克制状态徽标、清晰文案，以及由 Tailwind CSS v4、shadcn/ui、Radix primitives、Sonner 和 Iconify Tabler icons 组成的稳定 app shell。

文档正文默认使用中文，便于维护者快速扫读；章节标题、design token、component、route、protocol 和运维对象名可以保持英文，以便和 Stitch、代码、Storybook、浏览器调试和后端字段对齐。

**关键特征：**

- 克制的运维色彩，cyan 只作为少量动作和选中强调。
- 原生感系统字体，服务紧凑标签和机器值。
- 低阴影、细边框、色调分层，圆角克制而非可爱。
- 通过 `xp_ui_theme` 持久化 `system`、`light`、`dark` 主题偏好。
- 通过 `xp_ui_density` 持久化 `comfortable`、`compact` 密度偏好。

## Colors

调色板以冷静的运维中性色为基础，只有一个饱和 cyan 作为动作声音，amber 仅用于打破单一蓝灰感，语义色只用于状态。

### Primary

- **集群 Cyan** (`oklch(48% 0.08 205)`): 用于主操作、当前导航、选中状态、焦点环和关键链接。它必须稀缺；accent 应该标记当前路径或动作，而不是装饰静态内容。
  同一个值既做按钮填充又做链接和焦点环，所以按“对浅色背景仍满足 4.5:1”选值，而不是按鲜艳选值。
- **夜间 Cyan** (`oklch(70% 0.18 205)`): 深色主题主色。它需要足够明亮以识别动作，但不能变成霓虹。

### Secondary

- **温暖配置面** (`oklch(93% 0.04 44)`): 用于次级徽标、中性强调和低风险分组，让产品不要读成单一蓝灰系统。
- **深色工具面** (`oklch(29% 0.03 250)`): 深色主题下的 sidebar、menu 和分组控件表面。

### Tertiary

- **信息蓝** (`oklch(50% 0.10 230)`): 信息徽标、后端健康状态，以及 `xp-badge-info` 的文字角色。
- **配额绿** (`oklch(69% 0.17 150)`): 成功状态的填充与 chip 底色，只配 `success-foreground` 或
  `bg-success/22` 的深色文字使用。当作浅色背景上的文字时改用 `--success-text`
  (`oklch(48% 0.10 150)`)。
- **周期 Amber** (`oklch(78% 0.16 85)`): 警告与 partial cluster responses 的填充；当作文字时改用
  `--warning-text` (`oklch(50% 0.10 85)`)。
- **故障红** (`oklch(50% 0.20 25)`): 危险操作、失败请求，以及连接或策略已破坏的状态；深色主题用
  `oklch(68% 0.18 25)`。

### Neutral

- **浅控制面** (`oklch(98.5% 0.01 205)`): 浅色主题页面背景。
- **墨色 Slate** (`oklch(20% 0.03 240)`): 浅色主题正文和高重要性标签。
- **发丝边框** (`oklch(89% 0.01 240)`): 分隔线、表格外框和面板描边。
- **输入边界** (`oklch(64% 0.01 240)`, 深色 `oklch(52% 0.02 250)`): 表单控件唯一的可见边界，
  必须对页面背景与卡片达到 3:1；它比发丝边框深，因为它承担的是可辨识性而不是分隔。
- **深控制面** (`oklch(18% 0.02 250)`): 深色主题页面背景。
- **夜间面板** (`oklch(22% 0.02 250)`): 深色主题 card 和 popover surface。
- **夜间发丝线** (`oklch(30% 0.02 250)`): 深色主题分隔线和面板描边。

### Named Rules

**单一动作声音规则。** Primary cyan 只用于动作、选中、链接和焦点。不要把它撒在静态卡片、图标或装饰上。

**状态色规则。** Info、success、warning、destructive 是语义色。不要把它们当品牌装饰色使用。

## Typography

**Display Font:** system sans (`-apple-system`, BlinkMacSystemFont, "Segoe UI", system-ui, sans-serif)\
**Body Font:** system sans (`-apple-system`, BlinkMacSystemFont, "Segoe UI", system-ui, sans-serif)\
**Label/Mono Font:** 标签使用 system sans；ID、token、URL、端口和配额值使用 `ui-monospace`, SFMono-Regular, Menlo, Monaco, Consolas, "Liberation Mono", monospace。

**性格：** 字体系统应当原生、高效、精确。层级依靠字重、对齐和间距，而不是展示字体或超大标题。

### Hierarchy

- **Display** (600, `1.5rem`, `1.2`): 仅用于页面标题和最重要的 shell 级标题。
- **Headline** (600, `1.25rem`, `1.25`): dashboard、详情页和配置页中的 section heading。
- **Title** (600, `1.125rem`, `1`): card title、表格分组标签和 dialog title。
- **Body** (400, `0.875rem`, `1.5`): 主要界面文案、说明、表格正文和表单帮助。解释性长文本控制在 65 到 75ch；数据表可以更宽。
- **Label** (500, `0.75rem`, `1.33`): 徽标、紧凑按钮、表头、字段标签和元数据。
- **Mono** (500, `0.75rem`, `1.4`): 机器值。必须配合一致换行和复制入口，让值可检查。

### Named Rules

**产品字体规则。** 不要为标签、按钮、表格、数据或导航引入展示字体。调校好的单一系统字体就是产品声音。

## Elevation

xp 使用细边框、色调分层和极轻阴影的混合策略。深度用于识别表面和交互状态，不能让管理界面像一叠漂浮卡片。大多数 panel 静止时是 flat，以 `border-border/60` 或 `border-border/70` 建立边界；阴影只保留 `shadow-xs` 或 `shadow-sm`。

### Shadow Vocabulary

- **发丝抬升** (`box-shadow: var(--tw-shadow-xs)` through Tailwind `shadow-xs`): 用于 input、keyboard hint 和需要轻微触感分离的低风险控件。
- **面板抬升** (`box-shadow: var(--tw-shadow-sm)` through Tailwind `shadow-sm`): 用于 card、table shell 和 primary button 的静止状态。
- **焦点环** (`box-shadow: 0 0 0 3px var(--ring)` as Tailwind
  `focus-visible:ring-[3px] focus-visible:ring-ring`): 用于键盘和校验焦点。这是交互反馈，不是装饰光晕。
  它是不透明实色：20% 透明度的环只有 1.4:1，达不到 1.4.11 对焦点指示的 3:1，实色在浅色 6.3:1、深色 7.5:1。

### Named Rules

**Flat First 规则。** 如果一个表面能用边框和色调背景解释，就先这样做，再考虑 elevation。

## Components

组件应该精确、可重复。它们基于 shadcn/ui primitives、app-level wrappers，并通过 `Icon` 组件使用 Iconify Tabler icons。

### Buttons

- **Shape:** 默认按钮使用 `rounded-xl`，紧凑按钮使用 `rounded-lg`。
- **Primary:** 使用 `bg-primary text-primary-foreground`、`h-10 px-4 py-2`、`text-sm font-medium` 和 `shadow-sm`。
- **Hover / Focus:** hover 将背景调整到 `primary/90`（叠在同色填充上，文字仍为 4.8:1）；focus 使用共享 3px 实色 ring。disabled 状态使用透明度并阻止 pointer events。
- **Secondary / Ghost / Danger:** secondary 使用 outline 或中性表面，ghost 只在 hover 时使用 accent，danger 使用 `bg-destructive text-destructive-foreground`。
- **Icons:** 按钮可包含 Tabler icons；仅图标按钮如果含义不够显而易见，必须有 accessible label 或 tooltip。

### Chips

- **Style:** 状态 chip 使用 full rounded、紧凑尺寸和低透明语义背景，例如 `info/14`、`success/14`、
  `warning/18`、`destructive/14`；chip 上的文字只由与底色同族的 `-foreground` 或 `dark:text-*` 承担，
  浅色背景上的正文级语义文字改用 `--success-text` / `--warning-text`。
- **State:** chip 用于状态和紧凑元数据，不用于装饰。Health、leader、term、alerts、quota 和 endpoint status 应该能快速扫读，并在页面间对齐。

### Alerts

- 页面和局部提示统一使用 `Alert`，通过 `info`、`warning`、`success`、`error` 表达语义，正文使用主题前景色以保证明暗主题可读。
- 默认不设置 live region；动态状态按需使用 `status`，需要立即关注的错误使用 `alert`。字段校验、Toast、AlertDialog 和启动兜底保留各自语义。
- Alert 可以包含说明、列表和操作按钮；不要在业务页面手写独立的提示配色或容器。

### Cards / Containers

- **Corner Style:** 当前 card 和 panel 使用 `rounded-2xl`，由 root radius scale 支撑。
- **Background:** 主要 panel 使用 `bg-card`，安静 panel 使用 `bg-muted/35`，嵌套 control surface 使用 `bg-background`。
- **Shadow Strategy:** 只有当表面需要从页面背景中分离时才使用 `shadow-sm`。
- **Border:** 使用 `border border-border/60` 或 `border-border/70`。不要使用粗侧边条 accent。
- **Internal Padding:** comfortable density 使用 `1.5rem`，compact density 通过 `--xp-card-padding` 使用 `1rem`。

### Inputs / Fields

- **Style:** 使用 `h-10`、`rounded-xl`、`border-input`、`bg-background`、`px-3 py-2` 和 `text-sm`。
- **Focus:** 将边框切到 `ring` 并应用 3px 实色焦点环。
- **Error / Disabled:** error 在字段附近使用 destructive 语义；disabled 使用透明度和 blocked cursor。API error 返回时保留已提交值。

### Navigation

- **Style:** App shell 使用稳定 sidebar 加顶部状态区。导航分组需要标签，图标来自 `tabler:`，当前路由必须清楚选中。
- **Typography:** 标签保持紧凑可读；route label 应匹配产品名词。
- **States:** hover 使用 accent surface，active 使用 primary 或 accent 并保证对比度，mobile 使用 Sheet 风格 drawer，而不是自定义导航模式。
- **Long labels:** 有界导航中的长名称应在静止时用边缘渐隐表达后续内容；允许动效时可在 hover 或
  focus 后于名称自身 viewport 内平移展示，且不能扩大外层纵向滚动容器。
  `prefers-reduced-motion` 下保持文字静止，并仅在真实溢出时使用项目 Tooltip 展示全文。

### Tooltips

- **Primitive:** 可见的悬浮或键盘 focus 补充说明统一使用 `@/components/ui/tooltip`，以共享 Portal、碰撞处理、主题、Escape 和无障碍行为。
- **Full values:** 名称、ID 或机器值需要展示全文时，Tooltip 内容应可换行且靠近触发对象；仅在可见值确实不足时出现。
- **Native UI:** 不得把 HTML `title` 作为可见全文提示或项目 Tooltip 的替代品。完整身份应通过可访问名称表达，而不是依赖浏览器原生气泡。

### Tables

- **Style:** 表格外壳使用 `xp-table-wrap`，具备横向 overflow、圆角、边框和 `shadow-sm`。
- **Density:** comfortable cell padding 为 `0.75rem`；compact cell padding 为 `0.5rem 0.625rem`。
- **Rows:** zebra row 使用 `bg-muted/25`；分隔线使用 `border-border/60`。
- **Data:** ID、URL、token、port 和 quota value 应使用等宽呈现和可预测对齐。

### Command and Dialog Surfaces

- **Command Palette:** Command-K 是专家入口，不是营销特效。结果应按运维目的地分组。
- **Dialogs:** dialog 用于阻断决策、危险确认和需要隔离的聚焦表单。常规编辑优先使用 inline 或 page-level flow。
- **Sheets:** Sheet 用于移动端导航或次级 panel，让用户仍能理解自己处于当前页面上下文中。

## Surfaces

Design System 描述的是 Vite 控制台。产品里还有第二个受承认的表面，它不属于上文 token 体系：

### OpenWrt 客户端管理页（`xp-client`）

- 源码是独立前端工程 `client-web/`（Vite + TypeScript，无 React），页面结构与逻辑按模块
  拆分；产物被内联成一份 HTML 文档，由 `xp-client --role daemon` 在路由器上提供。路由器
  Flash 与内存不容纳第二个 React 运行时，所以复用 token 与 recipe，而不是控制台的构建产物。
- token 不手抄：`client-web/src/styles/tokens.css` 由 `scripts/build-client-page.mjs` 从
  `web/src/styles.css` 的 `:root` / `.dark` 生成，`page.css` 只保留本页别名与组件 recipe。
- 颜色逐项对应 `web/src/styles.css` 的 `:root` 与 `.dark`：`background`、`card`、`foreground`、
  `card-foreground`、`primary`/`primary-foreground`、`secondary`/`secondary-foreground`、
  `muted`/`muted-foreground`、`accent`/`accent-foreground`、`destructive`/`destructive-foreground`、
  `border`、`input`、`ring`、`info`、`success`/`success-foreground`/`success-text`、
  `warning`/`warning-foreground`/`warning-text`、`overlay`。两套主题原样照抄。
- 圆角只用上文的 `rounded` 尺度：卡片 1rem、按钮与输入 1.25rem、小按钮与分段轨道 1rem、
  chip 与状态徽标 `full`。阴影只用 `shadow-xs`（输入、外框按钮）、`shadow-sm`（卡片、表格外壳、
  主色与危险按钮）、`shadow-lg`（对话框）。
- 字号只用本文件的层级：页面标题 `display` 1.5rem/600，卡片标题 `title` 1.125rem/600
  `tracking-tight`，正文 `body` 0.875rem，标签 `label` 0.75rem/500，机器值 `mono` 0.75rem/500。
- 组件按控制台的 recipe 组装：配置组 = `xp-card` + `xp-card-body`（1.5rem 内边距、1rem 间距）；
  端点表 = `xp-table-wrap`（独立外壳、圆角、边框、`shadow-sm`）+ `xp-table`（单元 0.75rem、
  行分隔 `border/60`、斑马行 `muted/25`）；状态与分类 = `xp-badge`（`rounded-full`、语义 tint）；
  结果提示 = `xp-alert`（`rounded-xl`、`border-*/30`、`bg-*/10`、正文用主题前景色）；
  按钮 = `ui/button.tsx` 的 outline / primary / ghost / danger 变体；输入 = `xp-input`。
- 主题跟随 `prefers-color-scheme`，因为路由器管理页没有控制台那套 `xp_ui_theme` 持久化；
  密度固定为 comfortable，不提供 `xp_ui_density` 切换。
- 纵向节奏只由容器的 `gap` 决定：卡片、`.stack`、`.field` 都是 `display: grid`，元素自身的
  UA 段落外边距必须清零（`p { margin: 0 }`）。一行说明与上一行之间就是 1rem，不允许出现
  30px 或 60px 的间距；空元素不占行（`p:empty { display: none }`），否则 `gap` 会为一个没有
  文字的提示行留出 16px。
- 对比度基线在两个表面共用同一组 token，实测（浅色 / 深色）：`primary-foreground` 对 `primary`
  5.97 / 8.36，覆写 hover 后 4.83 / 7.02；`text-destructive` 对 `card` 6.67 / 5.53；
  `--input` 边界对 `card` 3.36 / 3.15；焦点环实色 6.31 / 7.47；`--success-text` 6.24 / 7.90、
  `--warning-text` 6.05 / 9.18。任何一处再低于 AA，改的是 `web/src/styles.css` 的 token，
  两个表面一起变，客户端不另造值。
- 输入方式是桌面浏览器与指针键盘：不做触屏适配（见 Don't），窄视口不作为验收条件。
- 可访问性与控制台同级：每个控件有程序化标签、错误用 `role="alert"`、结果用 `aria-live="polite"`、
  轮询不得摧毁键盘焦点、正文与标签对比度按上一条记录。

## Do's and Don'ts

### Do:

- **Do** 通过 `UiPrefs` 使用 `xp-light` 和 `xp-dark`，并将 `xp_ui_theme` 持久化为 `system`、`light` 或 `dark`。
- **Do** 使用 `xp_ui_density` 驱动 comfortable 和 compact 下的 table、card、form spacing。
- **Do** 保持 primary cyan 稀缺：只用于动作、当前导航、链接、选中和焦点。
- **Do** 通过 `Icon` 组件渲染所有图标，并使用 `tabler:` 名称。
- **Do** 让机器值可检查：使用等宽文本、复制入口和安全换行。
- **Do** 使用项目 Tooltip 提供可见的悬浮或 focus 全文提示，并保留可访问名称。
- **Do** 为可复用组件覆盖 loading、empty、error、disabled、focus 和 destructive 状态。
- **Do** 先判断表面的输入方式再设计：桌面管理面按指针与键盘布线，触屏优先只留给真正的移动端表面。

### Don't:

- **Don't** 把 UI 做成赛博黑客玩具：不要霓虹绿终端、代码雨、电路板装饰或伪入侵视觉。
- **Don't** 在已认证产品界面中使用 hero metrics、销售文案、装饰渐变、glass cards 或重复图标卡片网格。
- **Don't** 用大于 `1px` 的 `border-left` 或 `border-right` 作为 card、list item、callout 或 alert 的彩色侧边条。
- **Don't** 使用渐变文字、UI 标签里的展示字体、bounce/elastic motion 或 page-load choreography。
- **Don't** 在现有兼容 token 之外引入新的纯黑或纯白中性色；新增 neutral 应向产品色相轻微着色。
- **Don't** 混用图标库，或绕过 Tabler/Iconify wrapper。
- **Don't** 使用浏览器原生 `title` 气泡承担用户可见的名称或机器值披露。
- **Don't** 给非触屏表面做触屏适配：不引入移动断点、不小于 `44px` 的触控目标补偿、
  手势交互或移动视口策略，也绝不为此牺牲桌面端的密度；`xp-client` 管理页即受此约束。
