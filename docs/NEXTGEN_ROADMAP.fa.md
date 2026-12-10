# نقشهٔ پیاده‌سازی معماری نسل بعد RUSQL

> **برای عامل اجرا:** هر بسته را با بازبینی مستقل و چرخهٔ آزمون شکست‌خورده/اصلاح/آزمون موفق اجرا کنید؛ برای اجرای مرحله‌ای از `superpowers:subagent-driven-development` یا `superpowers:executing-plans` استفاده کنید. علامت‌های زیر همگی کار آینده‌اند.

**هدف:** رسیدن از موتور فعلی به storage بازیابی‌پذیر و executor محدود، سپس ارزیابی
Bw-Tree، ‏io_uring و replication به‌صورت آزمایش‌های قابل‌تفکیک.

**معماری:** موتور v2 افزایشی با backend مرجع قابل‌حمل، commit coordinator واحد و
WAL redo-only؛ هستهٔ legacy مرجع صحت و مهاجرت است. acceleration و local-first
بعد از اثبات قرارداد پایه وارد companion crateهای مستقل می‌شوند.

**فناوری:** Rust 1.89 و std برای هسته؛ crossbeam-epoch، ‏io-uring و Rayon فقط در
بسته‌های آزمایشی مشروط به تصمیم dependency policy. نسخهٔ دقیق dependencyها هنگام
شروع هر آزمایش با MSRV و پلتفرم هدف بررسی و pin می‌شود.

**سند مبنا:** [معماری پیشنهادی](NEXTGEN_ARCHITECTURE.fa.md).

**وضعیت:** این فایل برنامهٔ مبناست؛ اجرای بسته‌های تحویل‌شده در
[گزارش اجرای نسل بعد](NEXTGEN_IMPLEMENTATION.fa.md) و شواهد آزمون ثبت شده است.
علامت‌های چک‌باکس تاریخی یک‌جا بازنویسی نشده‌اند تا معیارهای ریز حفظ شوند.
این سند master roadmap است. بسته‌های بزرگ pager، MVCC، Bw-Tree و replication هرکدام
پیش از اجرا spec و برنامهٔ خرد مستقل لازم دارند؛ این نقشه اجازهٔ اجرای همهٔ آن‌ها نیست.

## قیود سراسری

- هستهٔ فعلی: Rust 1.89، بدون dependency و `#![forbid(unsafe_code)]`؛ این سیاست حذف نمی‌شود.
- Linux/macOS/Windows مسیر baseline هستند؛ Linux-only acceleration همیشه اختیاری است.
- APIهای legacy، هدر دقیق `RUSQL` و schema/data موجود بدون مهاجرت صریح تغییر نمی‌کنند.
- API v2 افزایشی است؛ public catalog و `QueryResult::Select { rows: Vec<Row> }` قدیمی حفظ می‌شوند.
- تضمین Full، ack بعد از syncهای لازم در محیط پشتیبانی‌شده است؛ fallback ضعیف‌تر پنهانی ممنوع است.
- در شروع یک فرایند مالک و یک writer وجود دارد؛ readerهای هم‌زمان در همان فرایند مرحلهٔ بعدند.
- هدف، قابلیت همراه با شواهد صحت/خرابی/کارایی است؛ تاریخ انتشار یا ضریب سرعت تعهد نمی‌شود.
- وضعیت [READINESS.md](READINESS.md) و مسیر SQL در [ROADMAP.md](ROADMAP.md) فقط با شواهد تازه تغییر می‌کنند.

## گراف وابستگی و بسته‌های مستقل

```mermaid
flowchart LR
    P0["P0: Contract + fault harness"] --> P1["P1: v2 IDs + WriteBatch"]
    P1 --> P2["P2: WAL + recovery + snapshot"]
    P2 --> P3["P3: Pager + persistent B+tree"]
    P3 --> P4["P4: Snapshot readers + MVCC"]
    P1 --> P5["P5: Bounded scalar batches"]
    P4 --> P6["P6: Parallel reads + SIMD"]
    P5 --> P6
    P4 --> P7["P7: Bw-Tree experiment"]
    P3 --> P8["P8: io_uring experiment"]
    P4 --> P9["P9: Replication experiment"]
    P5 --> P10["P10: Release acceptance"]
    P4 --> P10
    P6 -.-> P10
    P7 -.-> P10
    P8 -.-> P10
    P9 -.-> P10
```

خط پیوسته پیش‌نیاز است؛ آزمایش‌های خط‌چین برای انتشار portable v2 الزامی نیستند.
P5 ابتدا روی adapter درون‌حافظه‌ای پس از P1 قابل‌توسعه است؛ اتصال نهایی آن به pager
پس از P3 انجام می‌شود. P6، P7، P8 و P9 پس از پیش‌نیازهایشان قابلیت کار موازی دارند؛
تغییر هم‌زمان قرارداد commit یا schema میان این شاخه‌ها مجاز نیست.

## نقشهٔ فایل‌های پیشنهادی

فایل‌های جدید زیر **در حال حاضر وجود ندارند**؛ ایجادشان جزو بستهٔ مربوط است.

| مسیر پیشنهادی | مسئولیت | بسته |
| --- | --- | --- |
| `src/storage/io.rs`، `src/storage/fault.rs` | I/O کامل، sync، fault injection؛ adapter ذخیرهٔ legacy | P0 |
| `src/v2/mod.rs`، `src/v2/ids.rs`، `src/v2/write_batch.rs` | API افزایشی، هویت و change set | P1 |
| `src/storage/format.rs`، `wal.rs`، `recovery.rs` | frame/codec، log و replay | P2 |
| `src/storage/checkpoint.rs`، `manifest.rs`، `migration.rs` | cut پایدار، انتخاب نسل و import legacy | P2 |
| `src/storage/pager.rs`، `page.rs`، `btree.rs`، `cache.rs` | cache و index دیسکی مرجع | P3 |
| `src/v2/txn.rs`، `commit.rs`، `snapshot.rs`، `mvcc.rs` | writer lease، visibility و version GC | P2/P4 |
| `src/query/bind.rs`، `batch.rs`، `operator.rs`، `budget.rs`، `cursor.rs` | اجرا و منابع محدود | P5 |
| `experimental/rusql-accelerated/` | composition runner و scheduling اختیاری | P6 |
| `experimental/rusql-bwtree/` | Mapping Table، delta و reclamation | P7 |
| `experimental/rusql-uring/` | Linux backend با safe interface | P8 |
| `experimental/rusql-replication/` | HLC، merge، inbox/outbox و protocol | P9 |
| `models/commit/`، `models/checkpoint/`، `models/bwtree/` | مدل، config و خروجی TLC | بستهٔ متناظر |
| `tests/support/`، `tests/fixtures/legacy/`، `tests/fixtures/v2/` | fault runner و fixtureهای مهاجرت | P0 تا P10 |

در P0، نمایش و قالب legacy از `catalog.rs` استخراج می‌شود؛ semantics و signatureهای
عمومی تغییر نمی‌کند. low-level executor فعلی facade و WAL را دور می‌زند، پس اتصال
v2 از `exec.rs` موجود بدون adapter و ممیزی مسیرهای mutation مجاز نیست.

## P0 — قرارداد مکتوب و failure harness روی موتور موجود

**ورودی:** `Catalog::save_to`، ‏`Database::{open,commit,execute_atomic}` و آزمون‌های storage/transactions.
**خروجی:** رفتار فعلی قابل مشاهده و fault injection قابل‌تکرار؛ هنوز ادعای WAL یا دوام تازه نداریم.
**فایل‌ها:** `src/catalog.rs`، `src/db.rs`، فایل‌های I/O بالا، `tests/storage_faults.rs`،
`tests/support/crash_child.rs`، fixtureهای legacy و workflow CI.

- [ ] fixtureهای schema، default، index سفارشی، mixed-case، NULL، binary و large numeric را از codec فعلی ثبت کن؛ round-trip و export/replay را با checksum نتیجه کنترل کن.
- [ ] `SaveIo` داخلی با عملیات write/sync/rename/sync-directory و خطای طبقه‌بندی‌شده تعریف کن؛ facade عمومی فعلاً همان `Result` فعلی را نگه دارد.
- [ ] برای write کوتاه، zero progress، write error، file sync، rename و directory sync در call شمارهٔ مشخص سناریو بنویس؛ انتظار موفق/ناموفق و فایل مقصد قدیم/جدید را دقیق مشخص کن.
- [ ] adapter std را به‌جای syscallهای پراکنده وصل کن و نشان بده failureهای قبل از rename، فایل/حافظهٔ قبلی و transaction قابل retry را حفظ می‌کنند.
- [ ] child process را در barrierهای نام‌گذاری‌شدهٔ پیش/پس از write، sync و rename متوقف کن؛ parent آن را kill و دوباره open کند. رفتار best-effort sync پوشهٔ legacy را دقیقاً ثبت کن و با Full v2 اشتباه نگیر.
- [ ] ترتیب failureها و seed را در failure report ذخیره کن؛ برای هر سناریو temp directory اختصاصی و cleanup مالکیت‌دار داشته باش.
- [ ] job صریح `cargo +1.89.0 check --all-targets` را در کنار matrix فعلی اضافه کن؛ نسخهٔ minimum toolchain نصب‌شده را در log نشان بده.

**آزمون متمرکز پس از ایجاد فایل‌ها:**

```sh
cargo test --test storage_faults
cargo test --test storage --test transactions --test schema_export --test index_names
```

**دروازه:** adapter رفتار موجود را عوض نکرده؛ تست‌های شکست قبل از اصلاح مشاهده شده‌اند؛
تفاوت process crash، sync failure و قطع برق در گزارش روشن است. چک‌های پایهٔ انتهای سند اجرا می‌شوند.

## P1 — هویت پایدار و WriteBatch در API افزایشی

**پیش‌نیاز:** P0. **ورودی:** AST/Value/prepared metadata موجود.
**خروجی:** `v2::Database` درون‌حافظه‌ای، `RowId`، ‏`TableId`، ‏`ColumnId`، ‏`WriteBatch` و adapter scalar.
**فایل‌ها:** `src/lib.rs` برای export افزایشی، `src/v2/*`،
`tests/v2_identity.rs`، `tests/v2_mutations.rs`، `tests/v2_compatibility.rs`.

- [ ] قرارداد key equality و identity مستقل از موقعیت Vec و PK را بنویس و تست حذف/compact/rename/تغییر PK اضافه کن؛ reuse ممنوعِ referenced ID را آزمون کن.
- [ ] insert/update/delete/schema را به change set خصوصی تبدیل کن؛ قبل از publication کل تغییرات، defaults و uniqueness را بررسی کن.
- [ ] swap کلیدهای unique، rollback، خطای statement در transaction و atomic batch را با موتور فعلی مقایسه کن.
- [ ] scalar adapter v2 را به validation/evaluation مشترک متصل کن؛ public structهای legacy یا ترتیب failureهای آن‌ها تغییر نکند.
- [ ] تست compile/use برای API قدیمی و handle آماده‌ای که از اجرای v2 مستقل است اضافه کن؛ schema version برای binding تعیین شود.

**دروازه:** ایندکس و full scan پس از هر mutation و rename برابرند؛ RowId در حذف،
rollback و export/import داخلی پایدار است؛ هنوز هیچ API هم‌زمان یا قالب دیسکی v2 منتشر نمی‌شود.

## P2 — WAL و recovery قابل‌حمل، پیش از pager پیچیده

**پیش‌نیاز:** P1. **ورودی:** WriteBatch معتبر و SaveIo/fault harness.
**خروجی:** WAL framed، snapshot کامل immutable نسل‌دار، recovery و commit receipt.
این مرحله هنوز تمام دادهٔ فعال را در RAM نگه می‌دارد؛ incremental WAL به معنای حل مقیاس RAM نیست.
**فایل‌ها:** WAL/recovery/checkpoint/manifest/migration، `src/v2/commit.rs` و `txn.rs`،
`tests/wal_recovery.rs`، `tests/checkpoint.rs`، `tests/migration.rs`، `models/commit/`.

- [ ] spec بایتی v2 را همراه fixture بایت واقعی برای header، frame، commit marker، snapshot footer و checksum منتشر کن؛ طول‌ها پیش از allocation محدود باشند.
- [ ] مدل volatile/durable/publication با writer lease، crash و commit نامعلوم بساز؛ `NoPartialCommit` و `AcknowledgedSurvivesRecovery` را در کران ثبت‌شده بررسی کن.
- [ ] codec و replay را ابتدا روی logهای truncate در تک‌تک مرزهای بایت و logهای duplicate/خراب آزمایش کن؛ tail ناتمام پیش از ack را از corruption میانی و حذف کامل suffix committed تفکیک کن. مورد آخر بدون witness مستقل الزاماً قابل‌تشخیص نیست و بیرون fault model دوام است.
- [ ] coordinator با صف bounded و یک writer بساز؛ begin/atomic/autocommit همگی از مسیر واحد بگذرند. انتشار قبل از sync و checkpoint تغییر uncommitted ممنوع باشد.
- [ ] `CommitReceipt { tx_id, commit_seq, durable_lsn }` و outcomeهای `NotCommitted`، `Committed` و `Unknown` را تعریف کن؛ خطای مبهم اتصال را تا recovery از نوشتن خارج کند.
- [ ] snapshot کامل generation-based را با sync داده، manifest و metadata منتشر کن؛ crash در هر مرحله باید به نسل معتبر قدیم یا جدید برسد و recovery دوباره قابل‌تکرار باشد.
- [ ] import offline legacy به مقصد مستقل بساز؛ exact values/schema/indexها را پس از reopen بررسی کن، source را نگه دار و fixtureهای migration را به CI اضافه کن.
- [ ] batching frameهای یک تراکنش و durable-prefix پیوسته را تست کن؛ group commit چندتراکنشی را از MVP خارج نگه دار. برای افزودن آیندهٔ آن، بستهٔ مستقل P2b با قرارداد lease handoff، provisional-state validation، failure گروه و receipt لازم است.

**آزمون‌های مشخص:** kill پیش/پس marker، پیش/پس sync، پیش/پس publication، crash حین
recovery دوم، کوتاه‌نویسی، disk-full شبیه‌سازی‌شده، corruption، outcome-unknown retry و
حفظ همهٔ ردیف‌ها/ایندکس‌های commit چندردیفی.

**دروازه:** هر ack پایدار در fault model پشتیبانی‌شده بازمی‌گردد؛ هیچ تراکنش نصفه
visible نیست؛ محدودیت filesystem/metadata در Full آزمایش و مستند است. دادهٔ عادی v2
با تغییر parser legacy یا overwrite خودکار فایل قدیمی ذخیره نمی‌شود.

## P3 — pager، cache محدود و B+tree دیسکی مرجع

**پیش‌نیاز:** P2. **ورودی:** stable IDs، WAL barrier، manifest و no-steal.
**خروجی:** index/page guard قابل‌حمل با cache سقف‌دار و checkpoint افزایشی.
**فایل‌ها:** pager/page/btree/cache، `tests/pager.rs`، `tests/btree_reference.rs`،
`tests/paged_recovery.rs`، `models/checkpoint/`.

- [ ] قالب pageهای ۴ KiB، overflow، pageLSN و generation را بنویس؛ تغییر از snapshot تخت P2 با format feature/version مشخص و migration fixture انجام شود.
- [ ] read/scan/upsert مرجع با ordering همان Value و RowId بساز؛ split و recovery را قبل از حذف ساختاری پیچیده تحویل بده.
- [ ] pin/eviction/dirty/in-flight bytes را charge کن؛ وقتی cache پر یا pin‌شده است allocation نامحدود یا deadlock رخ ندهد.
- [ ] صفحات copy-on-write یک cut committed را بنویس؛ مانع `durable_lsn >= page_lsn` و ترتیب sync manifest را در failure harness و مدل enforce کن.
- [ ] compact نسل‌ها و WAL retention را با زنده بودن snapshot/صفحات/مصرف‌کنندهٔ لاگ تست کن؛ هیچ pointer حافظه وارد فرمت نشود.
- [ ] dataset بزرگ‌تر از cache و RAM هدف را با workload قابل‌کنترل و اندازه‌گیری RSS اجرا کن؛ overflow و decode مخرب از بودجه خارج نشوند.

**دروازه:** reopen بدون materialize کل catalog، نتیجهٔ برابر با مرجع، cache محدود،
خرابی checkpoint بدون حذف نسل قابل‌بازیابی و fixture نسخهٔ P2 قابل مهاجرت.

## P4 — MVCC و snapshot readerهای هم‌زمان

**پیش‌نیاز:** P3. **ورودی:** page/version store و CommitSeq پایدار.
**خروجی:** read snapshot، writer lease و version reclamation محدود در یک فرایند.
**فایل‌ها:** snapshot/mvcc/txn/commit، `tests/mvcc.rs`، `tests/mvcc_retention.rs`.

- [ ] BEGIN/read-only و read-your-writes را برای schema و داده تعریف کن؛ write از snapshot قدیمی پیش از mutation با RetryConflict رد شود.
- [ ] publication اتمیک ردیف/ایندکس و schema را با readerهایی که در هر barrier شروع می‌شوند تست کن.
- [ ] آزمون writer رهاشده، rollback، failed commit، reader طولانی و lock release پس از مرگ فرایند اضافه کن.
- [ ] oldest snapshot، retained bytes و زمان pin را گزارش کن؛ عبور از سقف با busy/resource error قبل از پذیرش write جدید کنترل شود.
- [ ] API مالکیت snapshot/page guard را بدون unsafe در هسته پیاده کن؛ reader handle زنده نباید به صفحهٔ reclaim‌شده دسترسی پیدا کند.

**دروازه:** read-your-writes، نبود dirty read، snapshot ثابت، no partial commit،
GC ایمن و backpressure قابل‌پیش‌بینی؛ چند فرایند reader هنوز جزو قابلیت نیست.

## P5 — اجرای scalar در batch و بودجهٔ سراسری

**پیش‌نیاز:** P1؛ اتصال paged پس از P3. **خروجی:** batch operators و cursor جدید، همراه مسیر جمع‌شوندهٔ سازگار.
**فایل‌ها:** `src/query/*`، adapter در `src/v2/mod.rs`،
`tests/batch_equivalence.rs`، `tests/query_memory.rs`، `tests/cursor.rs`.

- [ ] binding از نام به ColumnId/offset و schema version بساز؛ Scope دارای Rc را بین workerها جابه‌جا نکن.
- [ ] batch حداکثر ۱۰۲۴ ردیف به‌همراه سقف بایت، null mask و variable-width buffers بساز؛ scan/filter/projection را scalar نگه دار.
- [ ] بودجهٔ operator state، output و queue را قبل از allocation charge کن؛ hash/group/DISTINCT/sort خارج از بودجه خطا بدهند؛ spill در این بسته نیست.
- [ ] API cursor با terminal success/error و drop/cancellation تعریف کن؛ API قدیمی همچنان collect کند و completion/error قدیمی را حفظ کند.
- [ ] differential matrix برای NULL، empty input، boolean، BLOB، 2^53، NaN/±0، lazy errors، overflow، duplicate joins و late errors در LIMIT 0 اجرا کن.
- [ ] stable ordinal برای ties و ترتیب مرجع هر مرحله تولید کن؛ انتخاب خطا ابتدا phase و سپس ترتیب ردیف/گروه و عبارت را رعایت کند. pair budget فعلی joinها در مسیر compatibility عوض نشود.

**دروازه:** نتایج/خطاهای collecting API با scalar برابرند؛ cursor محدودیت و خطای
پس از داده را صریح گزارش می‌کند؛ اندازهٔ state و صف در چند operator جمع و آزموده شده است.

## P6 — خواندن موازی و kernelهای SIMD منتخب

**پیش‌نیاز:** P4 + P5 و تصویب سیاست companion dependencies.
**خروجی:** executor آزمایشی read-only با fallback scalar؛ UPDATE موازی اضافه نمی‌شود.
**فایل‌ها:** `experimental/rusql-accelerated/` و تست‌های differential همان crate.

- [ ] scheduler سقف worker و in-flight batch مشترک با بودجه query داشته باشد؛ scan را با key rangeهای دقیق در یک snapshot تقسیم کن.
- [ ] no-gap/no-duplicate در boundaryها و splitها، ترتیب tie و تقدم خطا بر اساس phase/ترتیب مرجع را تست کن؛ خطای WHERE ردیف بعدی باید بر projection ردیف قبلی مقدم بماند. phase barrier حفظ شود و عملیات fallible بدون اثبات هم‌ارزی scalar بمانند؛ cancellation کار لازم پیشین را حذف نکند.
- [ ] SUM/AVG و عبارت‌های حساس به ترتیب را sequential نگه دار؛ kernel comparison/filter برای INTEGER/NULL را پیش از رشته/float تحویل بده.
- [ ] runtime CPU dispatch، scalar fallback، اجرای CPU بدون AVX-512 و cross-platform build را تست کن؛ memory safety contract intrinsics را جدا بازبینی کن.
- [ ] p50/p95/p99، throughput و peak memory را نسبت به P5 با durability/dataset یکسان ثبت کن؛ موارد کندتر روی مسیر مرجع بمانند.

**دروازه:** تمام ماتریس معنایی برابر است؛ کمبود ISA crash ایجاد نمی‌کند و هر
انتخاب مسیر سریع شواهد workload مشخص دارد. این خروجی تعهد acceleration پیش‌فرض نیست.

## P7 — Bw-Tree آزمایشی

**پیش‌نیاز:** P4، قرارداد access path ثابت و تصویب dependency/unsafe boundary.
**خروجی:** index آزمایشی، بدون تغییر مالکیت commit از coordinator.
**فایل‌ها:** `experimental/rusql-bwtree/`، `models/bwtree/` و workloadهای scan/update.

- [ ] mapping slot generation، base/delta representation، CAS failure/retry و identity reuse را مشخص کن.
- [ ] split/consolidation/parent separator/helping و range scan در snapshot را مستقل از SQL تست و مدل کن؛ فقط leaf-CAS را تحویل کامل ننام.
- [ ] ابتدا split-only با logical delete و rebuild/compaction آفلاین تحویل بده؛ structural merge/remove و reclamation دیسک را بستهٔ جدا تعریف کن.
- [ ] guard عمر کوتاه، retired bytes limit و جلوگیری از pin در I/O را enforce کن؛ ABA آدرس و ABA شناسه را جدا تست کن.
- [ ] recovered index را از page snapshot/WAL بازسازی و با B+tree مرجع مقایسه کن؛ commit چندردیفی با CASهای مستقل visible نشود.
- [ ] contention، read/write skew، زنجیرهٔ بلند، reader متوقف و split پیاپی را stress کن و سود/هزینهٔ حافظه را ثبت کن.

**دروازه:** semantic equivalence و recovery، مدل کران‌دار بدون counterexample
شناخته‌شده، unsafe audit و benchmark بازتولیدپذیر. claim lock-free دامنهٔ محدود و مستند دارد.

## P8 — io_uring / direct I/O آزمایشی

**پیش‌نیاز:** P3 و تصویب dependency/unsafe boundary؛ هیچ وابستگی به Bw-Tree ندارد.
**خروجی:** backend لینوکس با همان I/O و durability contract مرجع.
**فایل‌ها:** `experimental/rusql-uring/` و تست‌های capability/fault/order.

- [ ] capability probe و fallback پیش از write، تشخیص alignment و buffer pool سقف‌دار بساز؛ buffered/direct overlapping access را رد کن.
- [ ] ownership تا CQE، operation generation، error منفی، EOF، transfer کوتاه و cancellation race را تست کن؛ drop زودهنگام buffer مجاز نباشد.
- [ ] با CQEهای عمداً reorderشده ثابت کن WAL sync به writeهای کامل وابسته است؛ max completion را durable prefix حساب نکن.
- [ ] همان crash/failure matrix P2/P3 را روی backend جدید اجرا کن؛ ring unavailable یا permission-denied معنای commit را عوض نکند.
- [ ] WAL buffered/direct و داده buffered/direct را جدا benchmark کن؛ baseline مرجع بدون special kernel هم کار کند.

**دروازه:** هم‌ارزی durability، ownership و failure؛ سود اندازه‌گیری‌شده برای
پروفایل منتخب. شکست/تردید پس از write، recovery می‌خواهد و fallback حین commit ندارد.

## P9 — replication روی جدول‌های با قرارداد محدود

**پیش‌نیاز:** P4، stable identity و outbox هم‌تراکنش؛ مستقل از Bw-Tree و io_uring.
**خروجی:** replicated table آزمایشی با schema یکسان و merge قطعی؛ نه distributed SQL transaction.
**فایل‌ها:** `experimental/rusql-replication/` و تست‌های HLC/merge/protocol/retention.

- [ ] incarnation/counter/HLC پایدار، schema hash و replication epoch را مشخص کن؛ clone و backup restore نویسندهٔ مستقل هویت قدیمی را تکرار نکنند.
- [ ] property test همگرایی برای permutation/duplicate/replay و clock rollback/restart بنویس؛ overflow، skew خارج policy و stamp برابر با payload متفاوت باید خطای مشخص بدهند.
- [ ] replicated schema دارای PRIMARY KEY دلخواهِ مستقل از identity سراسری، secondary UNIQUE/FK یا DDL آفلاین را رد کن؛ ordinary table از این محدودیت تأثیر نگیرد.
- [ ] outbox با row write و inbox/dedup با merge در همان local transaction ثبت شوند؛ kill بین هر دو اثر باید atomic باشد.
- [ ] تمام envelope پیش از mutation اعتبارسنجی شود؛ receipt شبکه پس از commit پایدار صادر شود و retry اثر تکراری نداشته باشد.
- [ ] conflict دو ستون، delete/update هم‌زمان و جزئی‌برنده‌شدن ردیف‌های envelope را در مثال SQL و مستند API نشان بده؛ invariant چندردیفی مبدأ تضمین نشود.
- [ ] ACK پیوستهٔ هر origin را با gap tracking ثبت کن؛ دریافت sequence بالاتر، gap را ACK نکند. membership watermark، rejection frontier پایدار، سقف retention، eviction epoch و resnapshot را بساز؛ tombstone بر اساس TTL محلی پاک نشود و peer/پیام قدیمی نتواند داده را زنده کند.
- [ ] transport authenticated و حدود ورودی/صف را در integration contract تعریف کن؛ CRDT جایگزین احراز هویت نیست.

**دروازه:** replicaهای معتبر پس از تحویل تمام پیام‌ها state یکسان دارند؛ هیچ
ack بدون ثبت پایدار نیست؛ split-brain constraint policy و full-resnapshot اجباری آزموده‌اند.

## P10 — انتخاب قابلیت و پذیرش انتشار

**پیش‌نیاز انتشار portable:** P0 تا P5. آزمایش‌های P6 تا P9 فقط با gate خودشان وارد
پروفایل انتخابی می‌شوند. نگذشتن یک آزمایش مانع ارائهٔ portable v2 صحیح نیست.

- [ ] matrix قابلیت/OS/CPU/format را برای build انتخابی منتشر کن؛ نتیجهٔ CI واقعی را از هدف پشتیبانی تفکیک کن.
- [ ] تمام fixtureهای legacy/P2/paged، مسیر migration، backup/restore و rollback عملیاتی را روی نسخهٔ منتشرشونده اجرا کن.
- [ ] direct/prepared/atomic/CLI execution و schema-version invalidation را بررسی کن؛ API break بدون release note و تصمیم نسخه مجاز نباشد.
- [ ] workloadهای correctness و performance با revision، raw samples، seed، durability و machine profile منتشر شوند.
- [ ] نقص بحرانی data-loss/wrong-result یا outcome-unknown بدون recovery path باز نماند؛ crash proof یا سرعت بدون شواهد تبلیغ نشود.
- [ ] README، architecture، readiness و changelog فقط قابلیت‌های واقعاً تحویل‌شده را اعلام کنند.

## چک‌های مشترک و سنجش هر بسته

برای تغییرات Rust پایه، پس از تست‌های متمرکز و پیش از پایان بسته:

```sh
cargo fmt --all -- --check
cargo clippy --all-targets -- -D warnings
cargo test --all-targets
cargo test --doc
cargo test --release --all-targets
cargo +1.89.0 check --all-targets
git diff --check
```

برای هر companion crate ایجادشده، جداگانه از `cargo test --manifest-path
experimental/<crate>/Cargo.toml --all-targets` و check/MSRV همان manifest استفاده
می‌شود؛ `cargo test --all-targets` بستهٔ فعلی به‌تنهایی آزمایش این crateهای مستقل نیست.
test platform/ISA و ابزار memory model هر بسته به این چک‌های پایه افزوده می‌شود.
نام تست‌های جدید بالا پیشنهاد برای ایجاد است؛ اجرای آن‌ها پیش از ساخت بسته معنایی ندارد.

آزمون reference و optimized باید داده، schema، پارامتر، snapshot و durability یکسان
داشته باشند. اندازه‌گیری هر بار checksum نتیجه را کنترل می‌کند. معیار انتخاب
optimization بر اساس workload مشخص، confidence حاصل از نمونه‌های تکراری و هزینهٔ
حافظه/I/O است؛ از benchmark کوتاه واحد، speedup عمومی استخراج نمی‌شود.

## نقطهٔ شروع پیشنهادی و بازگشت

اولین واحد اجرا **P0 به‌تنهایی** است: failure harness و مرز I/O با حفظ رفتار موجود.
review آن بدون پذیرفتن schema جدید، dependency یا unsafe ممکن است. پس از آن P1 و
spec بایتی P2 بازبینی می‌شوند؛ اجرای هم‌زمان تمام بازنویسی توصیه نمی‌شود.

بازگشت از آزمایش، انتخاب backend مرجع است، مشروط به اینکه همان format و recovery
contract را بخواند. بازگشت از v2 به legacy، اجرای binary قدیمی روی source/backup
نگه‌داشته‌شده یا export/import صریح است؛ هرگز به معنای بازکردن فایل v2 با reader
legacy نیست. هر مرحله artifact، fixture و gate مستقل دارد تا توقف یک آزمایش
به از دست رفتن داده یا اجبار برای تکمیل همهٔ معماری منجر نشود.
