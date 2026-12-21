# Git

[English](#git) · [Türkçe](#türkçe) · [Español](#español) · [Русский](#русский) · [中文](#中文) · [日本語](#日本語)

The crate is named `git`, the command line program `gitx` (so it never shadows the real `git`) and the desktop app `gitx-gui`.

Git in pure Rust: no git program, no C library, no hooks or filter programs ever run. It reads and writes the same
repositories git does, and its output is checked against git itself in `tests/against_git.rs` (`git fsck --strict`
passes on what it writes, `git diff` output matches byte for byte, pack indexes match git's byte for byte).

- Objects, loose and packed (delta chains, alternates), pack indexing on receipt and pack writing for push
- Refs with lock files and reflogs, packed refs, config files with includes
- The index (versions 2 to 4), `.gitignore`, `core.autocrlf`, symlinks and the executable bit
- status, diff (Myers, unified patches, renames), log (with path simplification), merge bases, revision names
- add, rm, restore --staged, commit (and --amend), branch, switch, reset, tag, merge (three-way with conflict
  markers and index stages), stash
- fetch, pull, clone, push and ls-remote over smart HTTPS through Netwrd; tokens from `CASCADE_GIT_TOKEN`,
  `GH_TOKEN`/`GITHUB_TOKEN` (github.com) or `~/.git-credentials`

SSH remotes are not spoken; `git@host:owner/repo` addresses are used through their HTTPS form.

The `gitx` program offers the everyday commands: `cargo run -p git -- --help`.

## Programs and downloads

- `gitx`: the command line tool.
- `gitx-gui`: the desktop app.

Built for Windows, macOS, Linux, FreeBSD, NetBSD and OpenBSD. Releases: <https://github.com/washedbucket/Git/releases>. Website: <https://cascade-rs.com>.

License: BSD 3-Clause, see [LICENSE.md](LICENSE.md).

### For agents (MCP)

`gitx mcp` serves the program to an agent as a Model Context Protocol server on standard input and output.
Its tool, `git` (`directory`, `arguments`), runs one gitx command in a repository and returns what it printed.
Each call runs the program again without a shell, and hooks and filter programs never run. The agent can always
read (status, log, diff, show, ...); it can change the repository only when the server is started with `--write`,
and reach remotes only with `--network`. Build without the `mcp` feature to leave it out.

```json
{ "mcpServers": { "gitx": { "command": "gitx", "args": ["mcp", "--write"] } } }
```

## Standalone app

`app/` is a desktop app for this library, built on lwlaf: the commit graph with lanes, branch, remote and tag labels,
commit details with their diff, the working tree with stage and unstage, a commit box, a branch switcher and
Fetch, Pull and Push.

```
cargo run -p git-app -- path/to/repository
```

Without an argument it opens the repository of the last run (kept in `git/settings.json` in the user's config
folder); the Open folder button picks another one. The web part lives in `app/ui` (set `CASCADE_GIT_UI` to use another
copy). The app and the library are both BSD 3-Clause.

---

## Türkçe

### Git

Crate'in adı `git`, komut satırı programı `gitx` (böylece gerçek `git` ile çakışmaz) ve masaüstü uygulaması `gitx-gui`'dir.

Saf Rust ile Git: git programı yok, C kütüphanesi yok, hiçbir kanca veya filtre programı çalıştırılmaz. Git'in okuyup yazdığı depoların aynısını okur ve yazar; çıktısı `tests/against_git.rs` içinde git'in kendisiyle karşılaştırılır (yazdığı çıktı `git fsck --strict` denetimini geçer, `git diff` çıktısı bayt bayt eşleşir, paket indeksleri git'inkiyle bayt bayt aynıdır).

- Nesneler, gevşek ve paketlenmiş (delta zincirleri, alternates); alınan paketlerin indekslenmesi ve push için paket yazma
- Kilit dosyalı ve paketlenmiş referanslar, reflog'lar, include'lu yapılandırma dosyaları
- İndeks (sürüm 2 ila 4), `.gitignore`, `core.autocrlf`, sembolik bağlantılar ve çalıştırılabilir bit
- status, diff (Myers, birleşik yamalar, yeniden adlandırmalar), log (yol sadeleştirmeli), birleştirme tabanları, revizyon adları
- add, rm, restore --staged, commit (ve --amend), branch, switch, reset, tag, merge (çakışma işaretleri ve indeks aşamalarıyla üç yönlü), stash
- Netwrd üzerinden akıllı HTTPS ile fetch, pull, clone, push ve ls-remote; belirteçler `CASCADE_GIT_TOKEN`, `GH_TOKEN`/`GITHUB_TOKEN` (github.com) veya `~/.git-credentials` üzerinden alınır

SSH uzak sunucuları desteklenmez; `git@host:owner/repo` adresleri HTTPS biçimleriyle kullanılır.

`gitx` programı günlük komutları sunar: `cargo run -p git -- --help`.

### Programlar ve indirmeler

- `gitx`: komut satırı aracı.
- `gitx-gui`: masaüstü uygulaması.

Windows, macOS, Linux, FreeBSD, NetBSD ve OpenBSD için derlenir. Sürümler: <https://github.com/washedbucket/Git/releases>. Web sitesi: <https://cascade-rs.com>.

Lisans: BSD 3-Clause, bkz. [LICENSE.md](LICENSE.md).

#### Ajanlar için (MCP)

`gitx mcp`, programı standart girdi ve çıktı üzerinden bir Model Context Protocol sunucusu olarak bir ajana sunar.
Aracı, `git` (`directory`, `arguments`), bir depoda tek bir gitx komutunu çalıştırır ve yazdırdığını döndürür.
Her çağrı programı kabuk kullanmadan yeniden çalıştırır; kancalar ve filtre programları hiçbir zaman çalışmaz. Ajan her zaman okuyabilir (status, log, diff, show, ...); depoyu yalnızca sunucu `--write` ile başlatılmışsa değiştirebilir ve uzak sunucularla yalnızca `--network` ile iletişim kurabilir. `mcp` özelliği olmadan derlerseniz bu özellik dahil edilmez.

```json
{ "mcpServers": { "gitx": { "command": "gitx", "args": ["mcp", "--write"] } } }
```

### Bağımsız uygulama

`app/`, bu kütüphane için lwlaf üzerine kurulmuş bir masaüstü uygulamasıdır: şeritli commit grafiği, dal, uzak sunucu ve etiket adları, diff'li commit ayrıntıları, aşamaya alma ve aşamadan çıkarma ile çalışma ağacı, commit kutusu, dal değiştirici ve Fetch, Pull ve Push.

```
cargo run -p git-app -- path/to/repository
```

Argüman verilmezse son çalıştırmanın deposunu açar (kullanıcının yapılandırma klasöründeki `git/settings.json` içinde tutulur); Open folder düğmesi başka bir depo seçer. Web kısmı `app/ui` içindedir (başka bir kopyayı kullanmak için `CASCADE_GIT_UI` ayarlayın). Uygulama ve kütüphane ikisi de BSD 3-Clause lisanslıdır.

---

## Español

### Git

El crate se llama `git`, el programa de línea de comandos `gitx` (para no tapar nunca al `git` real) y la aplicación de escritorio `gitx-gui`.

Git en Rust puro: no se ejecuta ningún programa git, ninguna biblioteca C ni ningún programa de hooks o filtros. Lee y escribe los mismos repositorios que git, y su salida se compara con el propio git en `tests/against_git.rs` (`git fsck --strict` pasa sobre lo que escribe, la salida de `git diff` coincide byte a byte y los índices de paquetes coinciden byte a byte con los de git).

- Objetos, sueltos y empaquetados (cadenas de deltas, alternates), indexado de paquetes al recibirlos y escritura de paquetes para push
- Referencias con archivos de bloqueo y reflogs, referencias empaquetadas, archivos de configuración con includes
- El índice (versiones 2 a 4), `.gitignore`, `core.autocrlf`, enlaces simbólicos y el bit de ejecución
- status, diff (Myers, parches unificados, renombrados), log (con simplificación de rutas), bases de fusión, nombres de revisión
- add, rm, restore --staged, commit (y --amend), branch, switch, reset, tag, merge (tres vías con marcadores de conflicto y etapas del índice), stash
- fetch, pull, clone, push y ls-remote sobre HTTPS inteligente a través de Netwrd; los tokens vienen de `CASCADE_GIT_TOKEN`, `GH_TOKEN`/`GITHUB_TOKEN` (github.com) o `~/.git-credentials`

No se habla con remotos SSH; las direcciones `git@host:owner/repo` se usan en su forma HTTPS.

El programa `gitx` ofrece los comandos habituales: `cargo run -p git -- --help`.

### Programas y descargas

- `gitx`: la herramienta de línea de comandos.
- `gitx-gui`: la aplicación de escritorio.

Compilado para Windows, macOS, Linux, FreeBSD, NetBSD y OpenBSD. Versiones: <https://github.com/washedbucket/Git/releases>. Sitio web: <https://cascade-rs.com>.

Licencia: BSD 3-Clause, véase [LICENSE.md](LICENSE.md).

#### Para agentes (MCP)

`gitx mcp` sirve el programa a un agente como servidor del Model Context Protocol por la entrada y salida estándar.
Su herramienta, `git` (`directory`, `arguments`), ejecuta un comando de gitx en un repositorio y devuelve lo que imprimió.
Cada llamada ejecuta el programa de nuevo sin shell, y los hooks y programas de filtros nunca se ejecutan. El agente siempre puede leer (status, log, diff, show, ...); solo puede modificar el repositorio cuando el servidor se inicia con `--write`, y solo puede acceder a remotos con `--network`. Compila sin la función `mcp` para dejarla fuera.

```json
{ "mcpServers": { "gitx": { "command": "gitx", "args": ["mcp", "--write"] } } }
```

### Aplicación independiente

`app/` es una aplicación de escritorio para esta biblioteca, construida sobre lwlaf: el grafo de commits con carriles, etiquetas de rama, remoto y etiqueta, detalles del commit con su diff, el árbol de trabajo con preparar y quitar de preparación, una caja de commit, un selector de ramas y Fetch, Pull y Push.

```
cargo run -p git-app -- path/to/repository
```

Sin argumentos abre el repositorio de la última ejecución (guardado en `git/settings.json` dentro de la carpeta de configuración del usuario); el botón Open folder elige otro. La parte web vive en `app/ui` (define `CASCADE_GIT_UI` para usar otra copia). La aplicación y la biblioteca son ambas BSD 3-Clause.

---

## Русский

### Git

Крейт называется `git`, программа командной строки — `gitx` (чтобы не затенять настоящий `git`), а настольное приложение — `gitx-gui`.

Git на чистом Rust: никакая программа git, C-библиотека или программы-хуки и фильтры не запускаются. Он читает и записывает те же репозитории, что и git, а его вывод сверяется с самим git в `tests/against_git.rs` (`git fsck --strict` проходит для записанного им, вывод `git diff` совпадает байт в байт, индексы паков совпадают с git байт в байт).

- Объекты, как свободные, так и упакованные (цепочки дельт, alternates); индексация паков при получении и запись паков для push
- Ссылки с файлами блокировок и reflog, упакованные ссылки, конфигурационные файлы с include
- Индекс (версии с 2 по 4), `.gitignore`, `core.autocrlf`, символические ссылки и бит исполняемости
- status, diff (Myers, унифицированные патчи, переименования), log (с упрощением путей), базы слияния, имена ревизий
- add, rm, restore --staged, commit (и --amend), branch, switch, reset, tag, merge (трёхсторонний с маркерами конфликтов и стадиями индекса), stash
- fetch, pull, clone, push и ls-remote по «умному» HTTPS через Netwrd; токены берутся из `CASCADE_GIT_TOKEN`, `GH_TOKEN`/`GITHUB_TOKEN` (github.com) или `~/.git-credentials`

SSH-удалённые репозитории не поддерживаются; адреса `git@host:owner/repo` используются в их HTTPS-форме.

Программа `gitx` предоставляет повседневные команды: `cargo run -p git -- --help`.

### Программы и загрузки

- `gitx`: инструмент командной строки.
- `gitx-gui`: настольное приложение.

Собирается для Windows, macOS, Linux, FreeBSD, NetBSD и OpenBSD. Релизы: <https://github.com/washedbucket/Git/releases>. Сайт: <https://cascade-rs.com>.

Лицензия: BSD 3-Clause, см. [LICENSE.md](LICENSE.md).

#### Для агентов (MCP)

`gitx mcp` отдаёт программу агенту как сервер Model Context Protocol через стандартный ввод и вывод.
Его инструмент `git` (`directory`, `arguments`) выполняет одну команду gitx в репозитории и возвращает напечатанное.
Каждый вызов запускает программу заново без оболочки; хуки и программы-фильтры никогда не запускаются. Агент всегда может читать (status, log, diff, show, ...); изменять репозиторий он может, только если сервер запущен с `--write`, и обращаться к удалённым репозиториям — только с `--network`. Соберите без функции `mcp`, чтобы исключить её.

```json
{ "mcpServers": { "gitx": { "command": "gitx", "args": ["mcp", "--write"] } } }
```

### Самостоятельное приложение

`app/` — настольное приложение для этой библиотеки на основе lwlaf: граф коммитов с дорожками, метки веток, удалённых репозиториев и тегов, детали коммита с его diff, рабочее дерево с индексацией и отменой индексации, поле для коммита, переключатель веток и Fetch, Pull и Push.

```
cargo run -p git-app -- path/to/repository
```

Без аргумента открывается репозиторий последнего запуска (хранится в `git/settings.json` в папке настроек пользователя); кнопка Open folder выбирает другой. Веб-часть находится в `app/ui` (задайте `CASCADE_GIT_UI`, чтобы использовать другую копию). Приложение и библиотека распространяются под BSD 3-Clause.

---

## 中文

### Git

该 crate 名为 `git`，命令行程序为 `gitx`（以免遮蔽真正的 `git`），桌面应用为 `gitx-gui`。

纯 Rust 实现的 Git：不会运行任何 git 程序、C 库，也不会执行钩子或过滤器程序。它读写的仓库与 git 相同，其输出在 `tests/against_git.rs` 中与 git 本身进行比对（它写出的内容通过 `git fsck --strict` 检查，`git diff` 输出逐字节一致，包索引与 git 逐字节一致）。

- 对象，包括松散对象和打包对象（delta 链、alternates）；接收时的包索引和推送时的包写入
- 带锁文件和 reflog 的引用、打包引用、包含 include 的配置文件
- 索引（版本 2 至 4）、`.gitignore`、`core.autocrlf`、符号链接和可执行位
- status、diff（Myers 算法、统一补丁、重命名）、log（含路径简化）、合并基、修订名称
- add、rm、restore --staged、commit（以及 --amend）、branch、switch、reset、tag、merge（三路合并，带冲突标记和索引阶段）、stash
- 通过 Netwrd 使用智能 HTTPS 进行 fetch、pull、clone、push 和 ls-remote；令牌来自 `CASCADE_GIT_TOKEN`、`GH_TOKEN`/`GITHUB_TOKEN`（github.com）或 `~/.git-credentials`

不支持 SSH 远程；`git@host:owner/repo` 形式的地址会以其 HTTPS 形式使用。

`gitx` 程序提供日常命令：`cargo run -p git -- --help`。

### 程序与下载

- `gitx`：命令行工具。
- `gitx-gui`：桌面应用。

支持 Windows、macOS、Linux、FreeBSD、NetBSD 和 OpenBSD。发布版本：<https://github.com/washedbucket/Git/releases>。网站：<https://cascade-rs.com>。

许可证：BSD 3-Clause，见 [LICENSE.md](LICENSE.md)。

#### 面向智能体（MCP）

`gitx mcp` 通过标准输入和输出，将该程序作为 Model Context Protocol 服务器提供给智能体。
它的工具 `git`（`directory`、`arguments`）在某个仓库中运行一条 gitx 命令，并返回其输出。
每次调用都会在不经过 shell 的情况下重新运行程序，钩子和过滤器程序永远不会运行。智能体始终可以读取（status、log、diff、show 等）；只有服务器以 `--write` 启动时才能修改仓库，只有以 `--network` 启动时才能访问远程。若不需要，可以在编译时去掉 `mcp` 功能。

```json
{ "mcpServers": { "gitx": { "command": "gitx", "args": ["mcp", "--write"] } } }
```

### 独立应用

`app/` 是基于 lwlaf 构建的该库桌面应用：包含带分支通道的提交图、分支、远程和标签标签、带 diff 的提交详情、可暂存和取消暂存的工作区、提交框、分支切换器，以及 Fetch、Pull 和 Push。

```
cargo run -p git-app -- path/to/repository
```

不带参数时会打开上次运行的仓库（保存在用户配置文件夹中的 `git/settings.json` 里）；Open folder 按钮可选择其他仓库。Web 部分位于 `app/ui`（设置 `CASCADE_GIT_UI` 可使用其他副本）。应用和库均采用 BSD 3-Clause 许可证。

---

## 日本語

### Git

クレート名は `git`、コマンドラインプログラムは `gitx`（本物の `git` を覆い隠さないように）、デスクトップアプリは `gitx-gui` です。

純粋な Rust による Git です。git プログラムも C ライブラリも使わず、フックやフィルタープログラムも一切実行されません。git と同じリポジトリを読み書きし、その出力は `tests/against_git.rs` で git 本体と照合されています（書き出したものは `git fsck --strict` を通過し、`git diff` の出力はバイト単位で一致し、パックインデックスは git のものとバイト単位で一致します）。

- オブジェクト（ルーズ形式とパック形式。デルタチェーンと alternates を含む）、受信時のパックのインデックス作成、push 用のパック書き込み
- ロックファイルとリフログ付きの参照、パック化された参照、include 付きの設定ファイル
- インデックス（バージョン 2 から 4）、`.gitignore`、`core.autocrlf`、シンボリックリンク、実行ビット
- status、diff（Myers、統合パッチ、リネーム）、log（パスの簡略化あり）、マージベース、リビジョン名
- add、rm、restore --staged、commit（と --amend）、branch、switch、reset、tag、merge（コンフリクトマーカーとインデックスのステージを含む 3 方向マージ）、stash
- Netwrd を通じたスマート HTTPS による fetch、pull、clone、push、ls-remote。トークンは `CASCADE_GIT_TOKEN`、`GH_TOKEN`/`GITHUB_TOKEN`（github.com）、または `~/.git-credentials` から取得します

SSH リモートには対応していません。`git@host:owner/repo` 形式のアドレスは HTTPS 形式に置き換えて使用します。

`gitx` プログラムには日常的なコマンドがあります：`cargo run -p git -- --help`。

### プログラムとダウンロード

- `gitx`：コマンドラインツール。
- `gitx-gui`：デスクトップアプリ。

Windows、macOS、Linux、FreeBSD、NetBSD、OpenBSD 向けにビルドできます。リリース：<https://github.com/washedbucket/Git/releases>。ウェブサイト：<https://cascade-rs.com>。

ライセンス：BSD 3-Clause。詳細は [LICENSE.md](LICENSE.md) を参照してください。

#### エージェント向け（MCP）

`gitx mcp` は、標準入出力を通じて、このプログラムを Model Context Protocol サーバーとしてエージェントに提供します。
その `git` ツール（`directory`、`arguments`）は、リポジトリ内で gitx のコマンドを 1 つ実行し、表示された内容を返します。
各呼び出しはシェルを介さずにプログラムを再実行します。フックとフィルタープログラムは実行されません。エージェントは常に読み取り（status、log、diff、show など）を行えます。リポジトリを変更できるのはサーバーが `--write` 付きで起動されたときだけで、リモートにアクセスできるのは `--network` 付きのときだけです。`mcp` 機能なしでビルドすると、この機能は含まれません。

```json
{ "mcpServers": { "gitx": { "command": "gitx", "args": ["mcp", "--write"] } } }
```

### スタンドアロンアプリ

`app/` は、lwlaf 上に構築されたこのライブラリ用のデスクトップアプリです。レーン付きのコミットグラフ、ブランチ・リモート・タグのラベル、差分付きのコミット詳細、ステージとアンステージができる作業ツリー、コミットボックス、ブランチ切り替え、そして Fetch、Pull、Push を備えています。

```
cargo run -p git-app -- path/to/repository
```

引数を省略すると、前回実行したリポジトリが開きます（ユーザーの設定フォルダー内の `git/settings.json` に保存されています）。Open folder ボタンで別のリポジトリを選べます。Web 部分は `app/ui` にあります（別のコピーを使う場合は `CASCADE_GIT_UI` を設定してください）。アプリとライブラリはどちらも BSD 3-Clause です。
