# معماری پیشنهادی نسل بعد RUSQL

تاریخ طرح: **۲۰۲۶-۱۲-۰۸** · به‌روزرسانی اجرا: **۲۰۲۶-۱۲-۰۹**

این سند چشم‌انداز Bw-Tree، ‏io_uring، ‏CRDT و اجرای برداری را به قراردادهای
ذخیره‌سازی، تراکنش، اجرا و مهاجرت تبدیل می‌کند. مسیر v2، WAL/checkpoint، pager مرجع،
cursor محدود و companionهای آزمایشی اکنون در checkout پیاده شده‌اند؛ مرزهای اتصال
SQL و محدودیت‌های هر بخش در [گزارش اجرا](NEXTGEN_IMPLEMENTATION.fa.md) ثبت شده است.
[نقشهٔ اجرا](NEXTGEN_ROADMAP.fa.md) وابستگی‌ها و معیار تحویل هر مرحله را مشخص می‌کند.

## ۱. مبنای واقعی و دامنه

مبنای بررسی، checkout فعلی در تاریخ بالا است: `HEAD=742f5f3` به‌همراه تغییرات
محلی موجود. گراف موجود graphify برای یافتن ارتباط‌ها پرس‌وجو شد، اما با توجه به
قدیمی بودن بعضی گره‌ها، ادعاهای زیر با کد و مستندات جاری تطبیق داده شدند.
این کار بررسی طراحی است؛ نتایج تاریخی آزمون‌ها به‌عنوان اجرای تازه گزارش نمی‌شوند.

| موضوع | وضعیت فعلی | نقطهٔ اتصال طراحی |
| --- | --- | --- |
| سیاست پروژه | Rust 1.89، بدون dependency، ‏`forbid(unsafe_code)` | [Cargo.toml](../Cargo.toml)، [lib.rs](../src/lib.rs) |
| تراکنش | `Arc<Catalog>`، کپی هنگام نوشتن، ذخیره پیش از انتشار | `Database::{begin,commit,execute_atomic}` در [db.rs](../src/db.rs) |
| ردیف و ایندکس | `Vec<Row>` و `BTreeMap<key, Vec<usize>>`؛ حذف، موقعیت‌ها را جابه‌جا می‌کند | `Table`، ‏`IndexDef` و عملیات mutation در [catalog.rs](../src/catalog.rs) |
| دیسک | قالب متنی با هدر دقیق `RUSQL`، فایل موقت، sync و rename؛ sync پوشه best effort | `Catalog::{save_to,load_from_limited}` |
| اتصال | قفل انحصاری sidecar در عمر اتصال؛ دیتابیس در حافظه جا می‌شود | `lock_path` و `Database::open_with_limits` |
| اجرا | scalar، materialized، همراه hash join محدود و top-k | [exec.rs](../src/exec.rs)، [topk.rs](../src/topk.rs) |
| معنای مقادیر | NULL سه‌ارزشی، مقایسهٔ دقیق INTEGER/REAL، ‏BLOB، ارزیابی تنبل | [value.rs](../src/value.rs)، [eval.rs](../src/eval.rs) |
| API عمومی | ساختارهای catalog و executor و فیلدهای آن‌ها عمومی‌اند | تعویض مستقیم نمایش داخلی، تغییر سازگاری API است |

شرح رفتار موجود در [ARCHITECTURE.md](ARCHITECTURE.md)، قرارداد تکمیل در
[READINESS.md](READINESS.md) و مسیر SQL در [ROADMAP.md](ROADMAP.md) معتبر می‌مانند.
UNION و تبادل داده مسیر موازی‌اند؛ این پیشنهاد ترتیب انتشار فعلی را خودکار عوض نمی‌کند.

### اصلاح فرض‌های متن اولیه

| فرض | صورت دقیق قابل‌اجرا |
| --- | --- |
| SQLite برای هر UPDATE کل صفحه را قفل و بازنویسی می‌کند | رفتار به حالت journal وابسته است؛ SQLite در WAL، frame اضافه می‌کند و خواننده و نویسنده می‌توانند هم‌زمان کار کنند. مقایسه باید روی workload و حالت مشخص باشد. [S1] |
| Bw-Tree یعنی کل دیتابیس بدون قفل است | CAS روی ایندکس، atomicity چند ردیف، isolation، دوام یا نبود انتظار برای I/O را تأمین نمی‌کند. [S2] |
| Epoch همان MVCC یا راه‌حل تمام ABAهاست | Epoch عمر اشاره‌گرهای حافظه را محافظت می‌کند؛ visibility، استفادهٔ دوباره از PageId و snapshot retention قراردادهای جدا دارند. [S3] |
| io_uring همراه O_DIRECT همیشه zero-copy و سریع‌تر است | io_uring رابط submission/completion است؛ direct I/O کش صفحهٔ فایل را دور می‌زند، اما کپی‌های موتور، latency و sync را حذف نمی‌کند. نتیجه به دستگاه و workload وابسته است. [S4، S5] |
| HLC و vector clock یک چیزند | HLC زوج زمان فیزیکی/شمارندهٔ منطقی است؛ `[A:5,B:2]` نمونهٔ vector clock است. HLC به‌تنهایی هم‌زمانی علّی را آشکار نمی‌کند. [S6] |
| LWW یعنی تعارضی رخ نمی‌دهد | LWW یک برندهٔ قطعی انتخاب می‌کند و ممکن است یک ویرایش معتبر را دور بیندازد؛ قیود بین ردیف‌ها خودبه‌خود حفظ نمی‌شوند. [S7، S8] |
| AVX-512 در هر دستور ۲۵۶ بایت را پردازش می‌کند | عرض رجیستر برداری ۵۱۲ بیت، یعنی ۶۴ بایت است؛ تعداد lane به نوع داده بستگی دارد و زمان اجرا تضمین یک کلاک ندارد. [S10] |
| ثبت در بافر WAL قبل از CAS برای دوام کافی است | تأیید commit پایدار باید بعد از sync موفق WAL و انتشار کامل تراکنش باشد. [S1، S12] |
| نوشتن TLA+ نبود race در Rust را ثابت می‌کند | TLC یک مدل مشخص و کران‌دار را بررسی می‌کند؛ تطابق کد، memory ordering و رفتار دستگاه نیاز به شواهد مستقل دارند. [S13] |

## ۲. انتخاب مسیر و مرز سیاست‌ها

سه مسیر بررسی می‌شود:

| مسیر | مزیت | هزینه و ریسک | تصمیم پیشنهادی |
| --- | --- | --- | --- |
| بازنویسی یک‌باره با همهٔ فناوری‌ها | آزادی کامل در ساختار | هم‌زمان تغییر قالب، تراکنش، API و اجرای SQL؛ دشواری تشخیص خطای داده | انتخاب نشود |
| ارتقای تدریجی در API فعلی | حفظ بخش بزرگی از اکوسیستم | `Table.rows` و `IndexDef.map` عمومی‌اند؛ تغییر پنهان آن‌ها ممکن نیست | مسیر مهاجرت بلندمدت |
| موتور v2 افزایشی با مرجع legacy و آزمایش‌های جدا | امکان مقایسه، بازگشت و تحویل مستقل | مدتی دو مسیر اجرایی و adapter نگهداری می‌شود | **مسیر پیشنهادی** |

موتور فعلی و قالب legacy مرجع سازگاری می‌مانند. موتور جدید ابتدا از API افزایشی
`rusql::v2` معرفی می‌شود. جایگزینی `Database` فعلی فقط پس از تصمیم نسخه‌بندی و
مهاجرت API انجام می‌شود؛ در این طرح حذف یا تغییر فیلدهای عمومی legacy مجاز نیست.

هستهٔ قابل‌حمل با standard library و Rust امن طراحی می‌شود. Bw-Tree مبتنی بر
crossbeam، ‏Rayon، intrinsics و io_uring در companion crateهای آزمایشی مستقل قرار
می‌گیرند. فعال کردن آن‌ها بدون dependency policy جدید ممکن نیست؛ ممنوعیت unsafe
از هسته برداشته نمی‌شود. داشتن dependency با unsafe داخلی نیز باید صادقانه در
قرارداد build آزمایشی بیان شود. این crateها وابستگی پیش‌فرض بستهٔ فعلی نخواهند بود.

هدف اولیه، یک فرایند مالک فایل، یک نویسنده و سپس چند snapshot reader در همان فرایند
است. دسترسی هم‌زمان چند فرایند، چند نویسنده و اجرای شبکه‌ای SQL خارج از این نسخه‌اند.
«local-first» به معنای همگام‌سازی replicaهای مستقل است، نه بازکردن هم‌زمان یک فایل مشترک.

## ۳. اجزا و مالکیت مسئولیت‌ها

```mermaid
flowchart LR
    Caller["Rust API / CLI"] --> Front["Lexer / Parser / AST"]
    Front --> Bind["Binder + schema version"]
    Bind --> Query["Scalar reference / bounded batches"]
    Query --> Read["Snapshot + access paths"]
    Query --> Write["Private WriteBatch"]
    Write --> Commit["Single writer commit coordinator"]
    Commit --> WAL["Framed WAL + durable prefix"]
    WAL --> IO["Portable IoBackend"]
    Commit --> Visible["Committed version publication"]
    Visible --> Read
    Read --> Pager["Pager + cache + reference B+tree"]
    Pager --> IO
    Recovery["Recovery + checkpoint"] --> WAL
    Recovery --> Pager
    Sync["Optional replication inbox / outbox"] --> Write
    IO -.-> Uring["Experimental Linux backend"]
    Read -.-> Bw["Experimental Bw-Tree index"]
```

| جزء | ورودی/خروجی قراردادی | مالک چه چیزی است؟ |
| --- | --- | --- |
| Binder | AST، bindings، schema version → نام‌های حل‌شده/ColumnId | اعتبارسنجی قبل از scan؛ schema-bound plan هرگز با schema ناسازگار استفاده نمی‌شود |
| Snapshot | `CommitSeq` و `SchemaVersion` → reader ثابت | ثبت/آزادسازی pin و watermark قدیمی‌ترین reader |
| WriteBatch | snapshot + تغییر ردیف/schema/index → مجموعهٔ اعتبارسنجی‌شده | تغییرات خصوصی؛ ردیف و تمام ایندکس‌هایش یک واحد commit هستند |
| Commit coordinator | WriteBatch → receipt یا خطای دارای outcome | writer lease، ترتیب commit، بودجهٔ صف و publication |
| WAL/recovery | رکوردهای framed → تراکنش‌های کامل قابل replay | LSN، checksum، commit marker و sync؛ HLC نقش LSN ندارد |
| Pager/checkpoint | PageId → page guard؛ checkpoint → manifest generation | cache، pin، dirty state، overflow و نگهداری صفحات زنده |
| Access path | snapshot + key range → RowId/version | همان ordering و equality مقادیر scalar؛ full residual predicate حفظ می‌شود |
| IoBackend | offset + owned buffer → completion مشخص | read/write کامل، sync، خطا و عمر buffer؛ مالک تراکنش نیست |
| Replication | envelope معتبر → WriteBatch؛ commit محلی → outbox | اعتبارسنجی schema، هویت replica، merge و checkpoint دریافت |

نام‌ها قرارداد طراحی‌اند، نه API پیاده‌شده. ساختار فایل و خروجی هر بسته در نقشهٔ
اجرا آمده است. اتصال experimental backend از طریق composition crate انجام می‌شود؛
هسته به crate آزمایشی وابسته نمی‌شود و چرخهٔ dependency ایجاد نمی‌گردد.

## ۴. هویت و مدل داده

- `TableId` و `ColumnId`: شناسهٔ پایدار و مستقل از rename؛ metadata تغییر schema
  همراه داده در یک تراکنش ثبت می‌شود.
- `RowId`: هویت داخلی پایدار، مستقل از موقعیت `Vec` و کلید قابل‌ویرایش کاربر.
  در جدول معمولی، شمارندهٔ پایدار و در جدول replicated، زوج شناسهٔ replica incarnation
  و شمارندهٔ پایدار است. reuse تا وقتی نسخه، WAL، reader یا replication به آن ارجاع دارد ممنوع است.
- `PageId`: هویت منطقی صفحه؛ generation برای تشخیص ارجاع کهنه در reuse لازم است.
  فایل، offset و pointer حافظه هویت صفحه یا ردیف نیستند.
- `CommitSeq`: ترتیب محلی commit و visibility؛ ‏`LSN`: موقعیت/ترتیب رکورد WAL؛
  ‏`HLC`: ترتیب نسخه‌های replication. این سه قابل‌جایگزینی با یکدیگر نیستند.
- `RowVersion`: payload یا tombstone، ‏RowId، ‏TxId و CommitSeq شروع اعتبار؛
  پایان اعتبار از زنجیرهٔ نسخه یا metadata معتبر مشخص می‌شود.
- ایندکس نسخه‌دار به RowId/version اشاره می‌کند؛ حذف و compact دیگر تمام
  referenceها را بر اساس جابه‌جایی ردیف بازنویسی نمی‌کنند.

شناسهٔ SQL کاربر، هویت داخلی RowId و logical page ID هرکدام فضای نام جدا دارند.
یک UPDATE کلید اصلی، identity داخلی ردیف را عوض نمی‌کند. UUID تصادفی یا digest
بدون قرارداد encoding و collision جایگزین این تعریف نخواهد شد.

## ۵. قرارداد تراکنش و انتشار

نسخهٔ نخست v2 نویسندهٔ واحد دارد. در مرحلهٔ MVCC، BEGIN یک snapshot ثبت می‌کند؛
اولین write، writer lease می‌گیرد. اگر snapshot دیگر آخرین commit نباشد، تراکنش با
`RetryConflict` و بدون اثر منتشرشده رد می‌شود. lease تا پایان commit/rollback نگه
داشته می‌شود. بنابراین چند نویسندهٔ snapshot قدیمی هم‌زمان merge نمی‌شوند.
read-your-writes از overlay خصوصی انجام می‌شود؛ reader دیگر فقط نسخه‌های committed
را در snapshot خود می‌بیند. DDL همان lease و تغییر schema version را لازم دارد.

این قرارداد فعلاً برای read-only snapshots و read/write transactions تعریف می‌شود؛
ادعای serializable چندنویسنده، predicate locking یا سازگاری isolation با SQLite ندارد.
نگه‌داشتن یک reader طولانی ممکن است history را زیاد کند؛ سقف retained bytes و سن
snapshot مشخص می‌شود و writer جدید پیش از پذیرش، خطای resource/busy می‌گیرد.

```mermaid
sequenceDiagram
    participant Q as SQL executor
    participant C as Commit coordinator
    participant W as WAL backend
    participant R as Snapshot readers
    Q->>C: Validated private WriteBatch
    C->>C: Reserve memory, IDs and index changes
    C->>W: Append redo records + complete commit marker
    W-->>C: All prerequisite writes completed
    C->>W: Sync WAL
    W-->>C: Sync succeeded through commit LSN
    C->>C: Publish complete commit and visible sequence
    C-->>R: New snapshots may see this commit
    C-->>Q: Durable receipt
```

شرایط قطعی:

1. اعتبارسنجی تمام ردیف‌ها و قیود، از جمله swap کلیدهای unique در یک UPDATE،
   پیش از نقطهٔ برگشت‌ناپذیر انجام می‌شود. ظرفیت publication قبل از sync رزرو می‌شود.
2. قبل از sync، نه SELECT دیگر، نه checkpoint و نه replication outbox تغییر
   uncommitted را به‌عنوان commit مشاهده نمی‌کند. نصب زودهنگام دلتا فقط با TxId
   نامرئی و commit table معتبر ممکن است؛ نسخهٔ اول از این پیچیدگی استفاده نمی‌کند.
3. publication با نسخهٔ immutable یا barrier انتشار انجام می‌شود: commit چندردیفی
   و تمام ایندکس‌هایش یک‌جا visible می‌شود. CAS مستقل روی چند slot این شرط را برآورده نمی‌کند.
4. در قرارداد writer lease فعلی، هر تراکنش پیش از ورود نویسندهٔ بعدی sync می‌شود؛
   batching چند frame همان تراکنش مجاز است. **group commit چند تراکنش در MVP نیست**.
   افزودن آن طراحی جدا برای واگذاری lease، اعتبارسنجی روی provisional committed
   state و شکست یک گروه می‌خواهد؛ receipt آن نسخه نیز فقط پس از پایداری marker
   خودش قابل صدور خواهد بود.
5. خطای validation/رزرو پیش از commit، `NotCommitted` است. خطای write/sync یا
   قطع اتصال پس از ثبت marker ممکن است `OutcomeUnknown` باشد؛ موفقیتِ نامعلوم
   نباید به‌صورت «قطعاً rollback شد» گزارش شود. اتصال در این حالت تا recovery
   نوشتن جدید نمی‌پذیرد. TxId/receipt برای بررسی نتیجه و retry بدون تکرار اثر لازم است.
6. در v2، ‏COMMIT پیش از marker می‌تواند retryable بماند؛ outcome نامعلوم نیاز به
   reopen/recovery دارد. این تفاوت با `Error` رشته‌ای و retry فعلی، در API جدید
   صریح است و قرارداد legacy خودکار تغییر نمی‌کند.

مرحلهٔ اول فقط `Durability::Full` ارائه می‌کند: ack پس از syncهای لازم تحت قرارداد
فایل‌سیستم پشتیبانی‌شده. async worker به معنای early acknowledgement نیست.
حالت relaxed/early-ack در این نسخه وجود ندارد. [S12]

## ۶. WAL، بازیابی و checkpoint

### شکل و ترتیب لاگ

هر frame شامل version، نوع، طول کران‌دار، TxId، ‏LSN و checksum است. payload برای
RowPut/RowDelete و تغییر schema دارای شناسه‌های پایدار و encoding canonical است.
commit marker محدودهٔ frameها، تعداد آن‌ها، CommitSeq و digest تراکنش را مشخص
می‌کند. شناسه‌ها، schema و metadata replication لازم نیز جزو همان commit هستند.
checksum تشخیص خرابی است؛ ابزار ترمیم یا محافظت در برابر مهاجم نیست.

نسخهٔ نخست **redo-only و no-steal** است: تغییرات uncommitted وارد صفحات پایهٔ
پایدار نمی‌شوند. recovery زیر قفل مالکیت، قبل از ارائهٔ اتصال اجرا می‌شود، فقط
تراکنش کامل committed را replay می‌کند و با TxId/CommitSeq و pageLSN تکرارپذیر است.
تکرار recovery پس از crash دیگر نباید داده را دوباره اضافه کند یا نیمه‌کاره منتشر کند.

tail کوتاه و ناتمام ناشی از write قطع‌شده، اگر خارج از commit کامل باشد، دور ریخته
می‌شود. checksum نامعتبر و corruption میانیِ قابل‌تشخیص، خطای corruption می‌دهند؛
در حالت مبهم، open به‌جای skip کردن frame خطا می‌دهد. اما حذف **کامل** انتهای WAL
که شامل یک یا چند commit بوده است، الزاماً با framing/checksum قابل‌تشخیص نیست.
v2 اولیه witness مستقل برای آخرین tail تأییدشده ندارد و تشخیص تمام انواع corruption
را تضمین نمی‌کند. دوام ack فقط در fault model با رعایت sync موفق توسط دستگاه و
فایل‌سیستم تضمین می‌شود؛ حذف عمدی یا loss خاموشِ suffix پایدار خارج از آن است.
تست write ناتمام پیش از ack با truncation عمدی پس از ack متفاوت است.

### checkpoint و قالب

نسخهٔ اول checkpoint یک cut سازگار از committed state می‌گیرد. فایل/segmentهای
نسل جدید immutable و copy-on-write هستند تا overwrite ناقص صفحه، نسل قبلی را از
بین نبرد. همهٔ صفحات و overflow chainها checksum و هویت generation دارند؛ manifest
شامل UUID دیتابیس، format version، feature flags، page size، schema root، checkpoint
CommitSeq و recovery-start LSN است.

ترتیب الزامی:

1. WAL لازم برای صفحات را sync کن: `durable_lsn >= page_lsn`.
2. صفحات snapshot انتخاب‌شده و footer کامل checkpoint را بنویس و فایل‌های داده را sync کن.
3. manifest نسل جدید را بنویس و sync کن؛ انتشار manifest/root و sync پوشهٔ لازم را کامل کن.
4. فقط پس از این مراحل، آن نسل برای recovery معتبر است. manifest قبلی و صفحات
   زندهٔ آن تا نقطهٔ reclamation محفوظ می‌مانند.
5. حذف WAL فقط تا کمینهٔ نیاز recovery، dirty-pageها و هر مصرف‌کنندهٔ نگه‌دارندهٔ
   لاگ مجاز است. snapshot pinها علاوه بر لاگ موردنیاز خود، صفحات/نسخه‌های زنده را
   نگه می‌دارند؛ replication outbox retention قرارداد جدا دارد.

`durable_lsn` بزرگ‌ترین **prefix پیوسته و sync‌شده** است؛ بیشترین CQE تکمیل‌شده
یا شمارهٔ آخرین درخواست ارسال‌شده نیست. fuzzy checkpoint، in-place overwrite و undo
در این نسخه تعریف نشده‌اند. [S1، S4]

صفحهٔ ۴ KiB نقطهٔ شروع فرمت paged است و در header ثبت می‌شود؛ اندازهٔ صفحه با
alignment لازم O_DIRECT یکی فرض نمی‌شود. ردیف/BLOB بزرگ از overflow page استفاده
می‌کند؛ عمق، طول، چرخه و مجموع بایت خواندن قبل از allocation کنترل می‌شود.

### دامنهٔ دوام و مهاجرت

تست process-kill روی Linux/macOS/Windows هدف پایه است. ادعای power-loss فقط برای
ترکیب مشخص OS/فایل‌سیستم محلی/دستگاه با sync فایل و metadata معتبر و شواهد مربوط
مجاز است؛ SIGKILL به‌تنهایی آزمون قطع برق نیست. backend فاقد barrier لازم، حالت Full
را با خطای capability رد می‌کند و بی‌صدا تضمین ضعیف‌تر ارائه نمی‌دهد.

reader و writer legacy با هدر دقیق `RUSQL` باقی می‌مانند. قالب v2 magic/version
متمایز دارد و با `RUSQL 2` به parser قدیمی تزریق نمی‌شود. مهاجرت offline و صریح است:
source تحت قفل خوانده، مقصد مستقل ساخته، schema/rows/defaults/index definitions و
مقادیر دقیق اعتبارسنجی، سپس sync می‌شود. تنها پس از بازکردن موفق مقصد، receipt
مهاجرت صادر می‌شود. source و برنامهٔ legacy برای بازگشت نگه داشته می‌شوند؛ downgrade
درجا یا نوشتن دو موتور در یک فایل مجاز نیست.

## ۷. pager و Bw-Tree

pager ابتدا به یک ordered index مرجع در Rust امن، سپس B+tree پایدار نسخه‌دار متصل
می‌شود. cache سقف بایت، pin count، eviction و backpressure دارد؛ workload بزرگ‌تر
از RAM باید با cache محدود کار کند. استفاده از buffer pool بدون سیاست eviction کافی نیست.

Bw-Tree آزمایش مستقل access path است: Mapping Table، ‏PageId/generation، صفحات پایهٔ
immutable، دلتاهای insert/delete، CAS، consolidation، split، نصب separator والد و
helping باید با هم طراحی شوند. نمونه‌ای که فقط دلتا روی یک کلید نصب می‌کند Bw-Tree
کامل محسوب نمی‌شود. ادغام ساختاری یا حذف صفحه پس از split-only MVP جداگانه بررسی می‌شود.
delta chain با سقف طول/بایت به consolidation یا backpressure می‌رسد.

pageهای پایدار هیچ pointer فرایندی ندارند. mapping و deltaهای RAM با snapshot و WAL
بازسازی می‌شوند. mutationها فقط به نسخه‌های committed با CommitSeq متصل می‌شوند؛
هنوز commit coordinator و barrier چندردیفی مالک visibility هستند.

Epoch guard فقط هنگام دسترسی کوتاه به ساختار حافظه نگه داشته می‌شود؛ هنگام I/O،
انتظار worker یا callback کاربر نگه داشتن آن ممنوع است. retired bytes، سن pin و
تأخیر reclamation اندازه‌گیری می‌شود. آزادسازی RAM با watermark snapshotهای MVCC،
آزادسازی صفحهٔ دیسک و دریافت CQE سه مسئلهٔ مستقل‌اند. [S2، S3]

تبدیل Bw-Tree به مسیر پیش‌فرض فقط بعد از اثبات هم‌ارزی scan/index، split/consolidation
و سنجش p95 و حافظه در برابر مرجع مجاز است. اصطلاح lock-free فقط برای عملیات مشخص
ساختار و تحت فرض allocation/reclamation مستند استفاده می‌شود.

## ۸. I/O قابل‌حمل و backend لینوکس

`IoBackend` معنای یکسانِ خواندن کامل، نوشتن کامل، flush پایدار و خطا را ارائه
می‌کند. backend مرجع با std I/O و worker/صف bounded کار می‌کند؛ runtime سنگین
برای معماری اجباری نیست. صف commit، WAL، checkpoint و prefetch سقف مستقل دارند؛
checkpoint نباید flush مربوط به commit را گرسنه نگه دارد.

backend آزمایشی io_uring باید:

- هنگام open، قابلیت ring/opcode، محدودیت محیط و alignment را تشخیص دهد؛ buffered
  fallback را فقط قبل از پذیرش write و با همان دوام انتخاب و در diagnostics اعلام کند.
- buffer را با مالکیت ثابت تا **completion واقعی** نگه دارد؛ drop درخواست و cancellation
  به معنای پایان دسترسی kernel نیست. pool سقف in-flight bytes و تعداد درخواست دارد.
- CQE را با operation ID/generation تطبیق دهد؛ مقدار `res`، short read/write، EOF،
  خطای منفی و zero progress را بررسی کند. partial transfer پیش از اعلام موفقیت تکمیل می‌شود.
- WAL sync را بعد از completion تمام writeهای مربوط صادر کند یا dependency chain
  آزموده‌شده داشته باشد. ترتیب SQE به‌تنهایی ترتیب completion یا fsync را تضمین نمی‌کند. [S4]
- alignment آدرس/offset/length را از capability معتبر بگیرد؛ `Vec<u8>` معمولی یا
  فرض همیشگی ۴ KiB کافی نیست. frameهای WAL padding و logical length مستقل دارند.
  دسترسی direct و buffered هم‌پوشان در یک فایل فعال ترکیب نمی‌شود. [S5]
- پس از failure مبهم حین write به backend دیگر سوئیچ نکند؛ اتصال را وارد مسیر
  recovery کند. fallback نباید write تکراری یا شکستن barrier را پنهان کند.

O_DIRECT تضمین durability نیست و برای WAL الزاماً بهترین انتخاب نیست. حالت داده و
WAL جدا benchmark می‌شوند؛ انتخاب پیش‌فرض بر اساس throughput، p50/p95/p99، CPU و
حافظه برای workload مشخص انجام می‌شود، نه نام syscall.

## ۹. اجرای برداری، SIMD و موازی‌سازی

نام‌ها یک‌بار به column offset/ID حل می‌شوند. `Batch` شامل بردارهای typed، null
bitmap، selection vector و ordinal پایدار ردیف است؛ اندازهٔ آغازین ۱۰۲۴ ردیف و سقف
بایت مستقل دارد. متن/BLOB دارای offset و buffer طول‌متغیر است؛ تمام جدول خودکار به
Arrow تبدیل نمی‌شود. Arrow-like بودن به معنای سازگاری IPC یا ABI با Arrow نیست. [S9]

ترتیب توسعه: scan/filter/projection scalar در batch، سپس operatorهای bounded، بعد
parallel read-only و در پایان kernelهای SIMD منتخب. UDF، spill، GPU و اجرای موازی
UPDATE در MVP نیستند. writer تمام write-set را قبل از commit اعتبارسنجی می‌کند.

قواعد سازگاری با موتور فعلی:

- `eval::Scope` فعلی `Rc<str>` دارد و Send/Sync نیست؛ آن را مستقیم به Rayon
  نمی‌فرستیم. plan immutable و batch metadata قابل‌اشتراک جایگزین انتقال Scope می‌شود.
- اعتبارسنجی schema، توابع و aggregate حتی روی ورودی خالی پیش از scan انجام می‌شود.
  NULL، BOOLEAN، integer/real دقیق نزدیک `2^53`، ‏NaN، ‏±0 و BLOB با scalar یکسان‌اند.
- AND/OR، ‏CASE و COALESCE روی laneهای غیرلازم عبارت خطادار را ارزیابی نمی‌کنند.
  kernel نامناسب scalar fallback دارد؛ cast تمام INTEGERها به f64 مجاز نیست.
- API قدیمی همچنان نتیجهٔ `Vec<Row>` جمع می‌کند و معادل streaming کم‌حافظه معرفی
  نمی‌شود. cursor جدید قرارداد جدا دارد: خطا ممکن است پس از چند batch برسد، پایان
  موفق فقط با terminal success مشخص است و drop زودهنگام completion query نیست.
- در API جمع‌شونده، LIMIT، حتی صفر، خطای projection/order ردیف‌های بعدی را پنهان
  نمی‌کند. بهینه‌سازی early stop فقط برای subset با اثبات بی‌خطا بودن یا API جدا ممکن است.
- ordinal از snapshot scan می‌آید؛ tie در ORDER BY/top-k مطابق ترتیب encounter
  مرجع حل می‌شود. نتیجه بدون ORDER BY تضمین عمومی ترتیب ندارد.
- SUM/AVG اعشاری و overflow ترتیبی با جمع درختی دلخواه معادل نیست؛ ابتدا ترتیب
  مرجع حفظ می‌شود. relaxed reduction به قرارداد عددی جدا نیاز دارد.
- error قابل‌مشاهده در کار موازی با **تقدم مرحلهٔ اجرا و سپس ترتیب مرجع در آن
  مرحله و عبارت** انتخاب می‌شود. موتور فعلی همهٔ خطاهای source/join و WHERE را
  پیش از projection و سپس ORDER BY مشاهده می‌کند؛ خطای WHERE ردیف بعدی باید
  بر خطای projection ردیف اول مقدم بماند. traversal گروه‌ها نیز مطابق ordering
  کلید گروه در مرجع است. phase barrier حفظ می‌شود و عملیات fallible بدون اثبات
  هم‌ارزی به scalar برمی‌گردد؛ cancel کار لازم برای تشخیص خطای مقدم را حذف نمی‌کند. [S11]

پارتیشن scan از بازه‌های key با کران دقیق `[lo, hi)` در یک snapshot ساخته می‌شود؛
شمارهٔ pageها ترتیب کلید را بیان نمی‌کند. split/consolidation یا تغییر index نباید
باعث جاافتادن/تکرار ردیف شود. ابتدا planner فقط scanهای immutable را موازی می‌کند.

budget مشترک query شامل source، hash-build، group، DISTINCT، sort، projection، output
و queue بین workerهاست. صف bounded و pre-reservation از ضرب مصرف حافظه در تعداد
هسته‌ها جلوگیری می‌کند. در نسخهٔ اول operator بیش‌ازحد بودجه خطا می‌دهد؛ spill
به دیسک یک پروژهٔ جدا با cleanup و crash contract است. قانون pair budget فعلی
hash/general join در API قدیمی حفظ می‌شود.

AVX-512 شرط اجرای برنامه نیست: تشخیص runtime و scalar fallback لازم است؛ x86 بدون
این قابلیت، ARM و build حداقل Rust باید کار کنند. intrinsics نیازمند unsafe در
crate جدا می‌مانند؛ autovectorization در هسته امن قابل‌اندازه‌گیری است. [S10]

## ۱۰. replication اختیاری و قیود SQL

replication برای جدول‌های صریحاً replicated فعال می‌شود؛ جدول‌های معمولی همان
قیود محلی SQL را دارند. در نسخهٔ اول replicated table فقط identity سراسری RowId
را unique می‌داند؛ PRIMARY KEY کاربر با مقدار دلخواه نیز تا زمانی که دقیقاً alias
همان identity سراسری و immutable نباشد پشتیبانی نمی‌شود. secondary UNIQUE، ‏FK،
‏CHECK بین‌ردیفی و تغییر schema آفلاین مجاز نیستند. NOT NULL و نوع payload طبق schema یکسان بررسی می‌شوند.
این محدودیت پاسخ روشن به تعارض است، نه فرض حفظ خودکار قیود. [S8]

هر envelope یک dot پایدار `(replica_incarnation_id, origin_seq)` دارد؛ sequence
برای envelopeهای committed هر origin پیوسته است و پس از restart از آخرین مقدار
committed بازیابی می‌شود. تمام تغییرات یک RowId در یک تراکنش به تصویر نهایی آن
coalesce می‌شوند. نسخهٔ ردیف دارای
`stamp=(physical_ms, logical_counter, replica_incarnation_id, origin_seq)` است.
ترتیب، lexicographic با encoding ثابت و tie-break قطعی replica است.

برای HLC محلی `(p,l)` و زمان دیواری `now`، در event محلی `p'=max(p,now)`؛ اگر
`p'=p` آنگاه `l'=l+1` و در غیر این صورت `l'=0` است. هنگام دریافت `(rp,rl)`:

```text
p' = max(p, rp, now)
l' = max(l, rl) + 1   if p' == p == rp
   = l + 1            if p' == p and p' != rp
   = rl + 1           if p' == rp and p' != p
   = 0                otherwise
```

rollback ساعت باعث کاهش stamp نمی‌شود. overflow counter خطا می‌دهد و wrap نمی‌شود.
پذیرش زمان بسیار جلوتر از سیاست skew خارج، quarantine می‌شود؛ سکوت دربارهٔ
clock skew قابل‌قبول نیست. مقدار عددی policy و encoding در spec پروتکل P9 تثبیت می‌شوند. [S6]

هویت replica incarnation، counter و پیشرفت HLC همراه تراکنش پایدارند؛ clone دیتابیس
برای نویسندهٔ مستقل باید incarnation جدید بگیرد. استفادهٔ مجدد از هویت با clock
reset ممنوع است. برای یک RowId، stamp برابر باید به payload/tombstone یکسان اشاره کند. stamp برابر
با محتوای متفاوت، خطای integrity در خارج از دامنهٔ CRDT معتبر است: batch ورودی
کامل پیش از mutation رد و peer قرنطینه می‌شود؛ این حالت با «اولین پیام برنده است»
حل نمی‌شود و تضمین همگرایی Byzantine ادعا نمی‌شود.

`merge(a,b)=max_stamp(a,b)` روی stateهای معتبر، associative، commutative و idempotent
است. tombstone همان register با stamp جدید است. کل ردیف یک register است؛ تغییر
هم‌زمان دو ستون متفاوت هم ممکن است یکدیگر را overwrite کند. LWW معادل wall-clock
«آخرین ویرایش واقعی» یا نگهداری تمام ویرایش‌ها نیست. [S7]

چرخهٔ داده:

1. commit محلی، ردیف و envelope outbox را در همان WAL transaction پایدار می‌کند؛
   recovery نباید داده را بدون event همگام‌سازی یا برعکس برگرداند.
2. envelope شامل database/replication epoch، schema hash، هویت نویسنده، TxId،
   sequence و نسخه‌های ردیف است. transport با احراز هویت خارج از هستهٔ SQL قرار دارد.
3. دریافت، schema/حدود/تمام stampها را بررسی و inbox dedup/progress و نتایج merge
   را در یک commit محلی ثبت می‌کند. ACK شبکه بعد از همین commit پایدار است و فقط
   بالاترین origin sequence **پیوسته** را اعلام می‌کند؛ رسیدن شمارهٔ ۹، ACK شمارهٔ
   مفقود ۸ نیست. gapها جدا نگهداری می‌شوند؛ HLC جایگزین delivery frontier نیست.
4. envelope کامل یک تراکنش در مقصد اتمیک اعمال می‌شود، اما LWW ممکن است فقط بعضی
   ردیف‌های آن را برنده کند. این **atomic visibility محلی** است؛ تضمین حفظ invariant
   چندردیفی تراکنش مبدأ در تمام replicaها داده نمی‌شود.
5. anti-entropy با checkpoint پیشرفت و full resnapshot در صورت نبود history انجام
   می‌شود. outbox ذخیرهٔ canonical داده نیست و retention محدود دارد.

GC tombstone با گذشت زمان محلی انجام نمی‌شود. تا وقتی همهٔ replicaهای عضو، پیشرفت
لازم را پایدار تأیید نکرده‌اند، tombstone نگه داشته می‌شود. حذف فیزیکی نیاز به
snapshot/anti-entropy کامل و rejection frontier پایدار دارد تا پیام تکراری قدیمی
پس از حذف dedup دوباره به‌عنوان دادهٔ تازه پذیرفته نشود. خارج کردن دستگاه برای
کنترل retention، replication epoch را عوض می‌کند و دستگاه حذف‌شده فقط با full
resnapshot و هویت مجاز جدید بازمی‌گردد؛ ارسال history قدیمی آن پذیرفته نمی‌شود.
backup restore هم نیاز به این بررسی دارد. پاک کردن صرف رکورد dedup نیز نباید
امکان resurrection را برگرداند. retain نامحدود tombstone فقط برای آزمایش کوچک
قابل‌قبول است؛ production به سقف storage و سیاست membership نیاز دارد. [S14]

## ۱۱. مدل رسمی، آزمون و شواهد کارایی

پیش از هم‌روند کردن publication، مدل TLA+ کوچک با دو writer پیشنهادی، دو reader،
دو ردیف و چند page ساخته می‌شود؛ writer lease همچنان فقط یکی را فعال می‌کند.
volatile/stable state، crash، sync، tail ناتمام، checkpoint و restart در مدل صریح‌اند.
برای Bw-Tree مدل جداگانهٔ CAS/split/consolidation لازم است.

invariantهای الزامی: نبود مشاهدهٔ commit جزئی، عدم مشاهدهٔ uncommitted، حفظ commit
تأییدشده پس از recovery در fault model، replay idempotent، عدم حذف WAL/page موردنیاز،
و یکتایی ردیف در range scan. liveness فقط تحت فرض fairness، خاتمهٔ I/O و آزاد شدن
pinها بررسی می‌شود. کران‌ها و خروجی TLC ثبت می‌شوند؛ «proof» بدون چنین artifactی
یا اثبات متناظر برای Rust ادعا نمی‌شود. [S13]

شواهد اجرا: fault injection در هر write/sync/rename، child-process kill در مرزهای
commit/checkpoint، fuzz decoderهای bounded، differential SQL در برابر scalar،
stress ساختار و property testهای permutation/duplicate پیام replication.
Miri یا ابزار race در صورت پشتیبانی برای unsafe companionها مکمل‌اند، نه اثبات نهایی.

برای هر optimization، revisionها، ماشین/OS/فایل‌سیستم، dataset، seed، warm/cold،
durability یکسان، تعداد worker، warmup، نمونه‌های خام، p50/p95/p99، throughput،
peak RSS، bytes copied، write amplification و نتیجهٔ correctness ثبت می‌شود.
در برابر baseline قابل‌حمل همان موتور مقایسه می‌شود؛ مقایسهٔ SQLite فقط با SQL و
تنظیمات durability و workload یکسان معنی دارد. هیچ speedup عددی در این سند تعهد نمی‌شود.

## ۱۲. منابع فنی

این منابع برای تعریف مفهوم و محدودیت‌اند؛ ترتیب تحویل و قرارداد v2 تصمیم پیشنهادی
این سند است. صفحات/مقاله‌ها در تاریخ سند با HTTPS بازیابی شدند؛ ابزار جست‌وجوی وب
در این محیط HTTP 400 برگرداند و بازیابی مستقیم منابع رسمی استفاده شد.

- **S1:** [SQLite: Write-Ahead Logging](https://www.sqlite.org/wal.html) — commit، concurrency و barrierهای checkpoint.
- **S2:** [Levandoski et al.: The Bw-Tree](https://www.microsoft.com/en-us/research/wp-content/uploads/2016/02/bw-tree-icde2013-final.pdf) — mapping، delta، consolidation و structural operations.
- **S3:** [Crossbeam epoch](https://docs.rs/crossbeam-epoch/latest/crossbeam_epoch/) — pin و deferred reclamation.
- **S4:** [io_uring(7)](https://man7.org/linux/man-pages/man7/io_uring.7.html)، [io_uring_enter(2)](https://man7.org/linux/man-pages/man2/io_uring_enter.2.html) — buffer، completion و ترتیب write/fsync.
- **S5:** [open(2): O_DIRECT](https://man7.org/linux/man-pages/man2/open.2.html) — alignment و محدودیت‌های direct I/O.
- **S6:** [Logical Physical Clocks and Consistent Snapshots](https://cse.buffalo.edu/tech-reports/2014-04.pdf) — HLC و رابطه با زمان و causality.
- **S7:** [Shapiro et al.: A comprehensive study of CRDTs](https://inria.hal.science/inria-00555588/document) — شرایط همگرایی و registerها.
- **S8:** [Bailis et al.: Coordination Avoidance in Database Systems](https://www.vldb.org/pvldb/vol8/p185-bailis.pdf) — invariantها و نیاز به coordination.
- **S9:** [Apache Arrow: Columnar format](https://arrow.apache.org/docs/format/Columnar.html) — validity bitmap و layoutهای طول‌متغیر.
- **S10:** [Rust 1.89 std::arch](https://doc.rust-lang.org/1.89.0/std/arch/index.html)، [AVX-512 i64 comparison](https://doc.rust-lang.org/1.89.0/core/arch/x86_64/fn._mm512_cmp_epi64_mask.html) — CPU dispatch و عرض/lane بردار.
- **S11:** [Rayon ParallelIterator](https://docs.rs/rayon/1.11.0/rayon/iter/trait.ParallelIterator.html) — ترتیب reduction و انتخاب خطا در کار موازی.
- **S12:** [PostgreSQL: Asynchronous Commit](https://www.postgresql.org/docs/current/wal-async-commit.html) — تفاوت acknowledgement و دوام.
- **S13:** [Lamport: Specifying Systems، فصل TLC](https://lamport.azurewebsites.net/tla/book-21-07-04.pdf) — دامنهٔ model checking.
- **S14:** [Apache Cassandra: Tombstones](https://cassandra.apache.org/doc/latest/cassandra/managing/operating/compaction/tombstones.html) — مسئلهٔ resurrection در replica عقب‌افتاده.
