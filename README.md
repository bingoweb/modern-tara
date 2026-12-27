# modern-tara

Kodda bir şeyi değiştirdiğimde, o satırların dilin ve çalışma ortamının en yeni kararlı sürümüne göre yazılıp yazılmadığını görmek istiyorum. "Bu kilit artık `System.Threading.Lock` olmalı", "bu `os.path.join` yerine `pathlib`", "bu döngü Rust'ta `let … else` ile yazılır" gibi şeyleri her seferinde aklımda tutmak yerine, bunları zaten bilen araçları çalıştıran tek bir komut yazdım.

modern-tara bir değişikliğe bakar, hangi dillere dokunduğunu ve projenin sürüm sabitlerini bulur, her dilin kendi modernleştirme kurallarını geçici bir kopyada çalıştırır ve yalnız değişen satırlardaki bulguları söyler. Taranan depoya hiçbir şey yazmaz.

## Neyi tarar

| Dil | Kullandığı araç | Okuduğu sürüm sabiti |
|---|---|---|
| C# / .NET | `dotnet format` (IDE ve CA kuralları) | `TargetFramework`, `LangVersion` |
| Rust | `cargo clippy` (pedantic ve modern deyim kuralları) | `edition`, `rust-version` |
| Cargo dosyaları (`cargo`) | yerleşik denetim, derleme yapmaz | `edition`, `rust-version`, `rust-toolchain.toml` |
| Python | `ruff` (UP, FURB, PTH, SIM) | ruff yapılandırmasındaki `target-version`, sonra `requires-python`, Poetry `python`, `setup.cfg` ve `setup.py` `python_requires`, `.python-version` (ilk bulunan; ayrıntı `docs/USAGE.md`) |
| JavaScript / TypeScript | ESLint, eslint-plugin-unicorn, typescript-eslint, es-x | `engines.node` |
| PowerShell | PSScriptAnalyzer | betiği çalıştıran kabuk |
| CSS | stylelint, use-baseline, @eslint/css | `browserslist` |
| Go | `go fix` modernleştiricileri (cmd/fix, `go vet -vettool` ile) | go.mod `go` satırı |
| C / C++ (`cpp`) | `clang-tidy` (sabit modernleştirme listesi) | `compile_commands.json` `-std=`, ardından CMake, ardından Meson |

Hiçbir kuralın yakalamadığı birkaç kalıp için ast-grep kuralları da var. Aynı işi daha kısa yapan bir yapı varken uzun yazılmış kodu da gösterir; aracın kendi düzeltmesi güvenli değilse bunu yalnızca uyarı olarak yazar.

Rust taraması bir çalışma alanında (workspace) yalnız değişen crate'leri
denetler; başka bir üye sonucu etkileyebilecekse çalışma alanının tamamına
döner.

`cargo` yığını `Cargo.toml`, `.cargo/config.toml` ve `rust-toolchain.toml`
dosyalarına bakar: eski edition ve resolver, eksik `rust-version`, edition
2024'ün artık kabul etmediği anahtar adları, işini standart kütüphanenin
yaptığı `lazy_static` ve `atty` gibi bağımlılıklar, bugün zaten varsayılan
olan ayarlar. Yalnız kabul edilmeyen anahtar adları kesin bulgudur ve
`--patch` ile düzeltilir; diğerleri uyarıdır. `--stacks rust` bu dosyaları
da kapsar. v0.11.0 ve sonrası sürümlerde kullanılabilir.

C/C++ yığını `.c .h .cc .cpp .cxx .hh .hpp .hxx` dosyalarını tarar.
Doğrudan derleme kaydı dili belirtmiyorsa `.h` C, `.hh .hpp .hxx`
C++ sayılır. Standart sabiti bulunamazsa C17/C++17 varsayılır; JSON'da
`found: false` ve kullanılan varsayım görünür. Derleme veritabanı olmadan da
tarar, ancak bağlam eksik olduğu için bütün bulgular düşük güvenlidir.
C++20 isteyen ranges ve C++23 isteyen print önerileri yükseltme planına girer;
C için ayrı listedeki `nullptr` önerisi C23 ister. Kesinlik için hem
clang-tidy'nin YAML düzeltmesi hem güvenli kural listesi gerekir; yalnız
`nullptr` ve `override` düzeltmeleri derleme bağlamıyla kesin sayılır.
Bunlar mevcut yama, baseline, waiver ve çıktı biçimlerini kullanır.
Ayrıntılar: [Stacks](docs/USAGE.md#stacks).

## Bulgu türleri

- **modern**: aynı işi, projenin şu anki sürümünde daha yeni ve daha kısa bir yapıyla yapmak mümkün.
- **needs-newer**: daha iyi yapı var ama sürüm sabitini yükseltmek gerekiyor; bulgu, hangi sabitin neye çıkacağını da söyler.
- **baseline**: kullanılan bir özellik, projenin hedeflediği tarayıcılarda ya da Node sürümünde henüz olmayabilir.

JSON raporundaki `upgrades` dizisi, etkin `needs-newer` bulgularını dil, sabit ve hedef sürüme göre toplar: başlangıç değerlerini, o hedefi isteyen bulgu sayısını, tekil kuralları ve dosya sayısını gösterir. `unlocks`, o hedefe çıkınca alt hedeflerle birlikte toplam kaç bulgunun açılacağını söyler; örneğin Python 3.13, 3.12 isteyen bulguları da kapsar. `waived` bulgular bu plana katılmaz. stderr özeti en çok bulgu açan ilk beş yükseltmeyi listeler (`-q` ile yazılmaz); GitHub iş özeti de bu bölümü gösterir. Alanların ayrıntıları: [JSON](docs/USAGE.md#json).

Her bulgunun bir de güven düzeyi var. Yalnızca düzeltmesi birebir, mekanik ve kodun davranışını değiştirmeyen bulgular kesin sayılır: aracın kendi güvenli düzeltmesi olanlar (ruff'ın `safe` düzeltmesi, clippy'nin `MachineApplicable` önerisi, ESLint'in otomatik düzeltmesi gibi) ve eski biçimi birebir yakalayan ast-grep kuralları. Bir insanın değerlendirmesi gereken her bulgunun güven düzeyi düşüktür.

## Kullanım

```
modern-tara scan --repo . --range origin/main..HEAD
modern-tara scan --repo . --range origin/main..HEAD --gate
modern-tara scan --repo . --files src/app.py --all-lines
modern-tara scan --repo . --range origin/main..HEAD --format github --json report.json
modern-tara scan --repo . --range origin/main..HEAD --format sarif --json report.json
modern-tara scan --repo . --range origin/main..HEAD --format github --sarif report.sarif
```

`--gate` yalnız kesin `modern` bulgu varsa 1 ile çıkar; `needs-newer` bulgular ile güven düzeyi düşük bulgular uyarı olarak yazılır. Değişen bir dosya taranamazsa (o dilin aracı yoksa, atlandıysa, dosya okunamadıysa, Clippy onu hiç derlemediyse, C# derleyicisi oradaki bir tipi bulamadıysa ya da o dil `--stacks` dışında bırakıldıysa) `--gate` 2 ile çıkar; bunu bilerek kabul etmek için `--allow-skipped <dil,...|all>` verilir. `--range a...b`, `b` dalını `a` ile ortak atasından bu yana tarar. Ayrıntılar: [docs/USAGE.md](docs/USAGE.md).

Kısa yazılışlar: `-q` (`--quiet`), `-V` ve `version` (`--version`), `-h` ve `help` (`--help`). Değer alan bir seçenek iki kez verilirse komut 2 ile çıkar; `--seçenek=değer` biçimi de kabul edilir.

`--format sarif`, SARIF 2.1.0 raporunu stdout'a yazar; `--json FILE` aynı anda JSON'u dosyaya kaydedebilir. `--sarif FILE` ise stdout biçiminden bağımsız olarak SARIF'i dosyaya yazar; böylece `github` ek açıklamaları veya `none` ile de kullanılabilir. Kesin `modern` bulgular `error`, diğerleri (`baseline` dahil) `warning` olur. İstisnalar gerekçeleriyle `external` suppression olarak rapora katılır. Parmak izi kural, göreli dosya yolu ve taranan satırın başındaki/sonundaki boşluklar ayıklanmış içeriğinden üretilir; satır numarası değişince aynı kalır. İçerik okunamazsa mesaj kullanılır. Taranamayan dosyalar ayrıca bildirilir; eksik tarama, `--allow-skipped` verilse bile SARIF'te `executionSuccessful: false` olarak görünür. Ayrıntılar: [SARIF](docs/USAGE.md#sarif).

Bazen eski biçim bilerek kalır: bir modül dizisi bitene kadar CommonJS, açılışı bekletmemesi gereken bir `.catch()` zinciri gibi. Bunları deponun kökündeki `modern-tara.toml` dosyasına kural, yol ve gerekçeyle yazıyorum (`# noqa`, `eslint-disable`, `#[allow]` gibi satır içi susturmalar bulguyu gizlemez); istenirse bir bitiş tarihi de veriliyor. Bu bulgular raporda `waived` olarak görünür ve kapıyı durdurmaz; süresi dolan istisnanın bulguları ise kendiliğinden yeniden sayılır.

```toml
[[waiver]]
rule = "unicorn/prefer-module"
paths = ["src/**/*.js"]
reason = "ES modül dizisi bitene kadar CommonJS"
expires = "2027-03-01"
```

SARIF parmak izi modern-tara'ya özgü sürümlü `partialFingerprints["modernTara/v1"]` alanındadır; GitHub'ın kendi hesapladığı `primaryLocationLineHash` alanını kullanmaz.

## Depo geneli modernleşme borcu

`scan --baseline-write FILE`, izlenen bütün dosyaların bütün satırlarını tarar
ve etkin bulguları dil × kural × dosya başına JSON sayımları olarak yazar.
Satır numarası içermez; sıralaması sabittir. Araç sürümü, UTC tarihi ve commit
de kaydedilir. Varsayılan dosya yolu yoktur; açıkça verdiğiniz yol depo içinde
de olabilir. Kaynak dosyalar değiştirilmez. Eksik taramadan baseline üretilmez
(`--allow-skipped` verilse bile).

```sh
modern-tara scan --baseline-write ../debt.json --format none
modern-tara scan --baseline ../debt.json --gate --json ../report.json
```

`--baseline FILE` aynı kapsamı yeniden tarar, sayısı artan kural/dosya çiftlerini
`regressions`, azalanları `improved` olarak raporlar; dosyayı güncellemez.
Waived bulgular sayılmaz. Silinen dosyalar iyileşmedir; Git'in tanıdığı yeniden
adlandırmalarda eski sayımlar yeni yola taşınır. Baseline commit'i klonda bulunmalı
(CI'da `fetch-depth: 0` kullanın). `--range` ile son revizyon, `--staged` ile indeks,
diğer durumda izlenen dosyaların çalışma kopyası taranır; `--files` ile birleşmez.
`--repo` alt klasör olsa da bütün depo taranır; izlenmeyen dosyalar dahil edilmez.

Bu modda `--gate`, yalnız sayısı artan bir çiftte kesin `modern` sayısı da
artmışsa 1 ile çıkar. Mevcut borç ve diğer artışlar kapıyı durdurmaz; diğer
artışlar uyarıdır. `--gate` olmadan herhangi bir regresyon 1 ile çıkar.
Regresyon yoksa 0; tarama hatası veya kapının kabul etmediği eksik kapsam varsa
2 olur. Hem kapıyı durduran regresyon hem eksik tarama varsa mevcut sözleşmedeki
gibi 1 önceliklidir. Baseline yazarken karşılaştırma yapılmaz, normal taramanın
0/1/2 sözleşmesi geçerlidir; dosya bulgu nedeniyle 1 ile çıkılsa da üretilir.

JSON raporunun `baseline: {file, total_before, total_now, regressions, improved}`
alanı karşılaştırmayı, stderr'deki `debt: 12 → 9 (−3)` satırı toplam değişimi
gösterir (`-q` ile kapanır). JSON/SARIF/GitHub biçimlerinde bütün etkin bulgular
görünmeye devam eder; ek açıklama seviyeleri kapı kararından bağımsızdır.
GitHub eylemine `with: { baseline: 'debt.json' }` verilebilir: tüm dillerin
yardımcı araçlarını kurar ve yalnız karşılaştırır. Bu seçenekler
v0.10.0 ve sonrası CLI sürümlerinde kullanılabilir.

## Düzeltme yaması

`--patch FILE`, yalnız değişen satırlardaki kesin ve istisna kapsamı dışındaki
`modern` bulguların güvenli düzeltmelerini geçici kopyada uygular; depodaki
kaynak dosyalarını değiştirmez. Araçların kendi düzeltmelerinden oluşan yamayı
yeniden tarar ve `git apply --check` ile doğrular:

```sh
modern-tara scan --range origin/main..HEAD --gate --patch ../modern-tara.patch --json ../report.json
git apply --check ../modern-tara.patch
git apply ../modern-tara.patch
```

`--patch - --format none` yalnız diff'i stdout'a yazar; JSON ayrıca
`--json FILE` ile kaydedilir. JSON'daki `patch: {file, files, hunks, skipped}`
özeti hangi dosya ve hunk'ların verildiğini, atlananların gerekçesini söyler;
`--patch` verilmezse bu alan bulunmaz. Kapının çıkış kodu ilk taramaya aittir.

Değişmemiş satıra taşan atomik düzeltme, çakışan düzeltmeler veya güvenle
kırpılamayan karışık hunk dosyanın tamamını yama dışında bırakır ve uyarılır.
Güvenli yerel düzeltmesi olmayan bulgu da atlanır; örneğin `fix:` alanı
olmayan ast-grep kuralı ya da yalnız öneri sunan bir kural için kod
uydurulmaz. Ruff'ın yalnız `safe`, Clippy'nin yalnız `MachineApplicable`
düzeltmeleri ve diğer araçların mevcut kesinlik kurallarına uyan kendi
düzeltmeleri kullanılır. Yama UTF-8 dosyaları destekler.

Yollar depo köküne göredir. Aralık taramasının yaması taranan son revizyona,
`--staged` yaması indekse uygulanır; çalışma kopyası farklıysa
`git apply --cached --check FILE` ile denetlenir. Çıktı yolu depodaki mevcut
bir dosyanın üzerine yazamaz; JSON, SARIF ve yama çıktıları ayrı yollar
kullanmalıdır. Ayrıntılar: [yama üretimi](docs/USAGE.md#suggested-patches).

## Commit öncesi kanca

`scan --staged`, commit'e girecek satırları ve dosya içeriklerini git indeksinden okur; kısmen eklenmiş bir dosyanın çalışma kopyasındaki değişikliklerini taramaya katmaz. pre-commit framework için depoda iki kanca var: `modern-tara` tüm dilleri tarar; `modern-tara-fast`, derleme gerektiren Rust, C#, Go ve C/C++'ı atlayıp Python, JS/TS, CSS ve PowerShell'i tarar. İkisi de `--gate` kullanır, yalnız ilgili kaynak ya da sürüm/yapılandırma dosyaları değiştiğinde çalışır ve `modern-tara`'nın PATH'te kurulu olduğunu varsayar. Kurulumdaki zip'i ve sabitlenmiş yardımcı araçlarını kullanırlar; kendileri araç kurmazlar.

Doğrudan çalıştırmak için:

```sh
modern-tara scan --staged --gate --format none
```

`--format none` stdout'a JSON yazmaz ve rapor dosyası oluşturmaz; stderr özeti ve çıkış kodu korunur (`--quiet` özeti de kapatır). `0` commit'e izin verir, `1` kesin `modern` bulgu nedeniyle, `2` ise hata veya taranamayan dil/dosya nedeniyle commit'i durdurur. Hızlı kanca Rust, C#, Go ve C/C++'ın atlanmasını `--allow-skipped rust,csharp,go,cpp` ile bilerek kabul eder; tam taramayı CI'da tutun. pre-commit, lefthook ve düz git kancası örnekleri: [docs/USAGE.md](docs/USAGE.md#pre-commit-and-lefthook).

## Claude Code kancası

C/C++ (`cpp`) derleme veritabanına ve birden çok standart geçişine bağlı olduğu için bu kancada çalışmaz; `scan` ile taranır.

Claude Code'da bir dosya düzenlendiği anda o dosyanın değişen satırlarına bakılsın diye `modern-tara hook` komutunu ekledim. `PostToolUse` kancası olarak çalışır: Claude Code'un gönderdiği JSON'u stdin'den okur; `Edit`, `Write` ya da `MultiEdit` bir JavaScript/TypeScript, CSS, Python, Rust (.rs), Go (.go), C# (.cs) dosyasına ya da Cargo'nun kendi dosyalarından birine dokunduysa ve dosya bir git deposundaysa, yalnız o dosyanın HEAD'e göre değişen satırlarını tarar (git'in henüz izlemediği yeni bir dosyanın tamamını). Kesin `modern` bulgu varsa bunları tek bir JSON nesnesiyle `additionalContext` olarak geri verir, yoksa hiçbir şey yazmaz. Rust, Go ve C# için kancada yalnız o dilin ast-grep katalog kuralları çalışır; clippy, go vet/fix ve dotnet format çağrılmaz. Tam tarama `scan` komutundadır. Sürüm sabitleri (edition/rust-version, go.mod `go` satırı, TargetFramework/LangVersion) derleme yapmadan okunur; sabiti okunamayan kurallar atlanır. PowerShell kesin `modern` bulgu vermediği için (WMI kuralının güven düzeyi düşük, sözdizimi denetimi `baseline`) her düzenlemede çalışmaz. Git'in yok saydığı dosyalara bakmaz; git'in izlemediği dosyalardan da `scan`'in hiç listelemediklerini (`node_modules`, `.venv` gibi bağımlılık klasörlerindekileri, `Cargo.toml` yanındaki `target` ile .NET projesinin `bin` ve `obj` klasörlerindekileri) atlar. Git'in izlediği bir dosya hangi klasörde olursa olsun `scan --gate`'teki gibi taranır. Hızlı kalsın diye değişen satırlar için git'e yalnız o dosyanın farkı sorulur (deponun dosya listesini yalnız JavaScript/TypeScript ve CSS taramaları, yapılandırma dosyalarını bulmak için okur) ve TypeScript tip bilgisi olmadan taranır: tip bilgisi isteyen typescript-eslint kuralları (`prefer-optional-chain`, `prefer-nullish-coalescing` gibi) kancada çalışmaz, `scan`'de çalışır. Depodaki `modern-tara.toml` istisnaları burada da geçerli.

`~/.claude/settings.json` içinde:

```json
{
  "hooks": {
    "PostToolUse": [{"matcher": "Edit|Write|MultiEdit", "hooks": [{"type": "command", "command": "modern-tara hook", "timeout": 60}]}]
  }
}
```

Bulgu varsa, yeniden doğrulanmış önerilen diff de başlık ve bağlam dahil en çok 40 satır ve 16 KiB olduğunda `additionalContext` içine eklenir; büyük yama kesilmez, bağlama eklenmez. Katalogdaki `fix:` alanı varsa bu destek Rust, Go ve C# için de geçerlidir; yeniden tarama da yalnız katalog kurallarını çalıştırır. Yama üretimi ve yeniden tarama mevcut toplam süre bütçesinin içindedir.

Rust, Go ve C# için ast-grep yoksa kanca sessizce atlar ve nedenini hook.log dosyasına yazar. Bu diller de aynı süre bütçesi ve bekleme mekanizmasına tabidir. Kanca her durumda 0 ile çıkar ve stderr'e bir şey yazmaz. Girdi okunamazsa, git ya da bir dilin aracı hata verirse ya da süre dolarsa sessiz kalır ve nedenini `%LOCALAPPDATA%\modern-tara\hook.log` dosyasına yazar (Linux'ta `$XDG_CACHE_HOME/modern-tara/hook.log`, `XDG_CACHE_HOME` tanımlı değilse `~/.cache/modern-tara/hook.log`; dosya 1 MiB'ı geçince `hook.log.1` adıyla kenara alınır, yeri `MODERN_TARA_HOOK_LOG` ile değişir). Bir çalışma en çok 15 saniye sürer; bu süre `MODERN_TARA_HOOK_TIMEOUT` ile saniye olarak değiştirilir, Claude Code'daki `timeout` ondan büyük kalmalı. Süre dolup bir dilin taraması durdurulursa o depodaki sonraki düzenlemeler 10 dakika boyunca o dili taramadan geçer. Yavaş sayılma eşiği `MODERN_TARA_HOOK_SLOW` ile saniye olarak verilir (varsayılan 5); bu eşikten uzun süren her çalışma, kendi süresi ve dillerin süreleriyle günlüğe yazılır. Ayrıntılar: [docs/USAGE.md](docs/USAGE.md#claude-code-hook).

## MCP sunucusu

`modern-tara mcp`, Claude Code, Codex ve diğer MCP istemcilerinin istedikleri
anda tarama çağırabildiği bir stdio sunucusudur. Dört araç sunar:
`scan` özet ve JSON raporu (`structuredContent`, bulgular ve yükseltmeler),
`patch` kesin bulguların doğrulanmış unified diff'i,
`baseline_compare` mevcut baseline ile borç karşılaştırması,
`explain_rule` kısa kural açıklaması ve belge bağlantısı.
Kapı davranışı yoktur; bulgu veya regresyon araç hatası sayılmaz.
Araçlar depoya ya da baseline dosyasına yazmaz; yama uygulanmaz.

Her tarama çağrısında `repo` mutlak bir Git çalışma ağacı yolu olmalı.
`scan` ve `patch`, `range`, `staged`, `files`, `all_lines` ve `stacks`
alır; `baseline_compare`, `repo`, `baseline` ve isteğe bağlı `stacks` alır.
`stacks` bir dizi, örneğin `["python", "js"]`.
Verilmezse Python, JS/TS, CSS, PowerShell, `cargo` ve Rust/Go/C#'ın yalnız derleme
yapmayan ast-grep katalogları çalışır; C/C++ atlanır. Rust, C#, C/C++ ve
cgo kullanabilen Go'nun tam araçları ancak açıkça istenirse çalışır:
`"stacks": ["rust"]` gibi. Bunlar geçici kopyada derleme yapabilir ve
kullanıcının yetkileriyle çalışır.

Claude Code'a eklemek için:

```sh
claude mcp add modern-tara -- modern-tara mcp
```

Proje kökündeki `.mcp.json` ile de tanımlanabilir:

```json
{
  "mcpServers": {
    "modern-tara": {
      "type": "stdio",
      "command": "modern-tara",
      "args": ["mcp"],
      "env": {"MODERN_TARA_MCP_TIMEOUT": "120"}
    }
  }
}
```

Codex için `~/.codex/config.toml`:

```toml
[mcp_servers.modern-tara]
command = "modern-tara"
args = ["mcp"]
env = { MODERN_TARA_MCP_TIMEOUT = "120" }
tool_timeout_sec = 150
```

Önce CLI ve yardımcı araçlar kurulmuş olmalı; `modern-tara` istemcinin PATH'inde
yoksa `command` alanına çalıştırılabilir dosyanın mutlak yolunu yazın.
Her çağrının toplam süre sınırı `MODERN_TARA_MCP_TIMEOUT` ile saniye olarak
ayarlanır (varsayılan 120). `notifications/cancelled`, süre aşımı ve stdin'in
kapanması ilgili alt süreçleri durdurur; sunucu iptalden sonra yeni çağrıları
kabul eder. stdout yalnız protokol içindir, günlükler stderr'e gider.

[Güncel kararlı MCP 2026-07-28](https://modelcontextprotocol.io/specification/2026-07-28/basic/versioning)
istek başına sürüm bilgisi ve `server/discover` ile desteklenir.
`initialize` kullanan istemcilerle 2025-11-25 veya 2025-06-18 müzakere edilir.
Araç girdileri, iptal ve kurulum ayrıntıları: [MCP server](docs/USAGE.md#mcp-server).

## Kurulum

[Sürümler](https://github.com/bingoweb/modern-tara/releases) sayfasından işletim sistemine uygun zip'i indirip açın. Sürüm iş akışı Windows x64 (`x86_64-pc-windows-msvc`), Linux x64 (`x86_64-unknown-linux-gnu`), Apple Silicon (`aarch64-apple-darwin`) ve Intel macOS (`x86_64-apple-darwin`) için `modern-tara-<hedef>.zip` üretir. macOS paketleri v0.10.0 ve sonrası sürümlerde kullanılabilir. Önce şunlar kurulu olmalı: Windows'ta `install-tools.ps1` için PowerShell 7.6 LTS ya da daha yenisi, Linux ve macOS'ta bash; tüm sistemlerde, betiğin `js/` klasöründe çalıştırdığı `npm ci` için Node. Sonra sabitlenmiş yardımcı araçları kurun:

```
scripts/install-tools.ps1   # Windows
scripts/install-tools.sh    # Linux ve macOS
```

`modern-tara`'yı her yerden çalıştırabilmek için PATH'e eklemek gerekir. Windows'ta zip'i açtığınız klasörü kullanıcı `Path` değişkenine ekleyin. Linux ve macOS'ta klasörün tamamı yerinde kalmalı (`js/`, `rules/` ve `tools.toml` çalıştırılabilir dosyanın yanında aranır); `~/.local/bin` içine `modern-tara` dosyasının `ln -s` ile sembolik bağını koyun ve bu klasör PATH'te değilse ekleyin.

macOS'ta yardımcı araçlar mimariye uygun arşivlerden kurulur; SHA256 doğrulaması `sha256sum`, yoksa `shasum -a 256` ile yapılır. PowerShell taraması için ayrıca PowerShell 7.6 LTS ya da daha yenisi gerekir; `pwsh` varsa PSScriptAnalyzer aynı PowerShell betiğiyle kurulur. Derleme önbelleği `~/Library/Caches/modern-tara/cache`, kanca günlüğü `~/Library/Caches/modern-tara/hook.log` yolundadır; `MODERN_TARA_CACHE` ve `MODERN_TARA_HOOK_LOG` ile değiştirilebilir.

clang-tidy için LLVM **23.1.7** sabitlidir. Windows/Linux x64 resmi arşivlerinin
tamamı indirilip SHA256'ları hesaplandı; betikler bu hash'leri doğrular,
LLVM'in başlık ve kütüphanelerini birlikte kurar. `-Only clang-tidy` /
`--only clang-tidy` yalnız bu aracı kurar. Resmi 23.1.7 sürümünde macOS
varlığı bulunmadığından macOS'ta yalnız **PATH'teki clang-tidy** kullanılır;
yoksa `cpp` atlanır ve kapı bunu bildirir. Bu sınırlama ve kurulum ayrıntıları:
[Pinned tools](docs/USAGE.md#pinned-tools).

Son olarak kurulumu denetleyin:

```
modern-tara --version
```

Bu komut kendi sürümünü ve bulduğu her aracın sürümünü yazar; sabitlenmiş bir araç yoksa ya da `tools.toml`'daki sürümden farklıysa ayrıca bir `warning:` satırı çıkar.

Araç sürümleri `tools.toml` içinde tek yerde durur. git 2.30 ya da daha yenisi gerekir; daha eski bir git ile tarama 2 ile çıkar ve nedenini söyler.

## GitHub Actions

Başlangıç iş akışını oluşturmak için deponuzda `modern-tara init` komutunu çalıştırabilirsiniz.

Eylem `runner.os` ve `runner.arch` değerlerine göre Windows/Linux X64 veya macOS ARM64/X64 zip'ini seçer; desteklenmeyen birleşimler 2 ile çıkar. macOS desteği v0.10.0 ve sonrası eylem ve CLI sürümlerinde kullanılabilir. Her platformun paketi aynı SHA256 ve build provenance denetiminden geçer.

```yaml
permissions:
  contents: read
steps:
  - uses: actions/checkout@3d3c42e5aac5ba805825da76410c181273ba90b1 # v7.0.1
    with:
      persist-credentials: false
  - uses: bingoweb/modern-tara@v0.12.0
```

Depoda yalnız en yeni beş kararlı sürüm tutuluyor; daha eski sürümler etiketleriyle birlikte siliniyor. Bu yüzden `@v0.12.0` gibi bir sabitleme eskidiğinde bir gün çalışmaz olur; sabitlemeyi zaman zaman daha yeni bir sürüme taşıyın.

Eylem sürümü indirir; zip'in bu deponun release iş akışında, aynı etiket için ve GitHub'ın kendi çalıştırıcısında üretildiğini (attestation) ve SHA256'sını doğrular. Yalnız değişikliğin dokunduğu dillerin araçlarını kurar, olaya göre seçtiği aralığı `--gate` ile tarar ve özeti iş akışı sayfasına yazar. Varsayılan dala yapılan push `before..sha` ile, zorla yapılan (force) push ortak atadan bu yana taranır; başka bir dala ya da etikete yapılan push, o dalın varsayılan dala eklediği her şeyle taranır. Eylem bir sürüm etiketinin commit'ine de sabitlenebilir (`@<commit>`): sürüm o commit'in `Cargo.toml`'undan okunur ve zip'in tam o commit'ten üretildiği de denetlenir. Ayrıntılar: [docs/USAGE.md](docs/USAGE.md#github-action).

`pull_request_target` altında eylem çalışmaz, 2 ile çıkar: bu olay temel deponun yazma yetkili anahtarı ve sırlarıyla çalışır, eylem ise pull request'in kodunu derler (Rust `build.rs`, MSBuild hedefleri). Bilerek açmak için `allow-pull-request-target: true` verilir; o zaman da işin yalnız okuma yetkisi olmalı, hiçbir sır kullanılmamalı ve `actions/checkout` `persist-credentials: false` ile çalışmalı. Riskin tamamı: [docs/USAGE.md](docs/USAGE.md#pull_request_target).

Eylem her etkin bulgu için dosya, satır ve sütun belirten bir GitHub ek açıklaması da üretir; PR'ın **Files changed** sekmesinde ilgili satırda görünür. Kesin `modern` bulgu `error`, diğer bulgular `warning` olur; `waived` bulgular için ek açıklama üretilmez. `with: { annotations: 'false' }` ile kapatılır; JSON raporu, iş özeti ve kapının çıkış kodu aynı kalır. GitHub bir adımda en çok 10 hata ve 10 uyarı ek açıklaması gösterir; sınır aşılırsa özet bunu söyler ve tüm bulguları (istisnalar dahil) yine listeler. CLI'de `--format github` ek açıklamaları stdout'a yazar; `--json report.json` ile JSON ayrıca dosyaya kaydedilir. Eylem bu biçimi destekleyen CLI'de Rust çıktısını kullanır, eski desteklenen sürümlerde aynı komutları JSON'dan üretir.

### SARIF yükleme

Eylemin `sarif` girdisi varsayılan olarak boştur; bir dosya yolu verilirse o dosyaya SARIF yazar, kendisi yükleme yapmaz. CLI'nin `--sarif` seçeneği v0.10.0 ve sonrası sürümlerde kullanılabilir. Code scanning'e yüklemeyi ayrı bir adım yapar:

```yaml
permissions:
  contents: read
  security-events: write
steps:
  - uses: actions/checkout@3d3c42e5aac5ba805825da76410c181273ba90b1 # v7.0.1
    with:
      fetch-depth: 0
      persist-credentials: false
  - uses: bingoweb/modern-tara@v0.12.0
    with:
      sarif: modern-tara.sarif
  - uses: github/codeql-action/upload-sarif@v4
    if: ${{ !cancelled() && hashFiles('modern-tara.sarif') != '' }}
    with:
      sarif_file: modern-tara.sarif
      category: modern-tara
```

Yükleme koşulu, kapı bulgu nedeniyle adımı durdursa da üretilen raporu gönderir. modern-tara yalnız değişen satırları raporladığı için bu rapor tüm deponun taraması sayılmaz; değişiklikte görünmeyen bulgular sonraki yüklemede kapanabilir. Tam depo görünümü için ayrı bir kategoriyle `args: --all-lines` kullanın. [Yükleme örneği ve ayrıntılar](docs/USAGE.md#uploading-sarif).

## Bilmeniz gerekenler

Rust ve C# taramaları projeyi derler. Bu, deponun `build.rs` dosyalarının, procedural makrolarının ve MSBuild hedeflerinin sizin kullanıcı yetkinizle çalışması demek; güvenmediğiniz bir depoda çalıştırmayın.

## Lisans

MIT
