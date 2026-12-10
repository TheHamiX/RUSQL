# وضعیت پیاده‌سازی نسل بعد RUSQL

این سند نتیجهٔ پیاده‌سازی نقشهٔ RUSQL از فایل پیوست است. لایهٔ جدید افزایشی
است و فرمت و API قدیمی را جابه‌جا نمی‌کند. هستهٔ اصلی هنوز بدون وابستگی خارجی
و با Rust 1.89 ساخته می‌شود؛ بسته‌های `experimental/` عمداً opt-in هستند.

## مسیر استفادهٔ v2

کتابخانهٔ جدید در `rusql::v2` قرار دارد:

```rust
use rusql::v2::Database;

let mut db = Database::open("app.rusql")?;
db.execute_atomic(
    "CREATE TABLE users (id INTEGER PRIMARY KEY, name TEXT);\
     INSERT INTO users VALUES (1, 'Ada')",
)?;
let view = db.snapshot()?;
let cursor = view.query_cursor(
    "SELECT id, name FROM users WHERE id >= 1 LIMIT 100",
    rusql::query::CursorLimits::default(),
)?;
for batch in cursor { println!("{}", batch?.len()); }
db.checkpoint()?;
# Ok::<(), Box<dyn std::error::Error>>(())
```

`Database::new()` حافظه‌ای است. `open` فایل v2 را با هدر مستقل `RUSQLW2`، شناسهٔ
پایدار پایگاه، قفل انحصاری و recovery باز می‌کند. `connect()` فقط یک handle جدید
برای همان coordinator است؛ یک writer lease وجود دارد و readerهای snapshot هم‌زمان
می‌توانند بخوانند. writer قدیمی پس از publication با snapshot قبلی commit را با
`RetryConflict` می‌گیرد. خطای قبل از اولین write قابل retry است؛ خطای بعد از شروع
نوشتن یا sync به `OutcomeUnknown` تبدیل می‌شود و تا reopen، coordinator را fence
می‌کند.

هویت‌های `TableId`، `ColumnId` و `RowId` مستقل از جایگاه `Vec` هستند. حذف، rename،
تغییر کلید و compact داخلی شناسهٔ ردیف‌های زنده را دوباره استفاده نمی‌کند. هر
commit یک `CommitReceipt { tx_id, commit_seq, durable_lsn }` دارد. metadata محدود و
تراکنشی برای adapterهای replication و outbox/inbox هم از همان WAL عبور می‌کند.

## WAL و checkpoint

`src/storage/wal.rs` یک log framed و checksummed دارد:

1. هدر ۶۴ بایتی شامل نسخه، شناسهٔ پایگاه، sequence پایه و LSN پایه؛
2. frame تراکنش با اندازهٔ bounded و checksum هدر؛
3. payload و marker جداگانهٔ commit با checksum کامل؛
4. replay فقط durable prefix را می‌پذیرد و tail ناقص را کنار می‌گذارد؛ corruption
   میانی، duplicate یا reference آینده خطای fail-closed است؛
5. checkpoint ابتدا تصویر checksummed را با sync داده و rename اتمی منتشر می‌کند،
   سپس WAL را با LSN یکنواخت rotate می‌کند.

در MVP گروهی از چند transaction وجود ندارد: writer lease تا پایان sync حفظ می‌شود.
بودجهٔ replay هم header/frame/trailer را می‌شمارد، بنابراین frame خالی نمی‌تواند
سقف recovery را دور بزند. `IoFactory` و observerهای per-instance برای تزریق
short-write، zero-progress، sync، rename و directory-sync وجود دارند.

`src/storage/pager.rs` یک B+tree دیسکی ۴ KiB مستقل با COW، overflow chain، tombstone،
root manifest، pageLSN و cache/pin محدود است. این pager مرجع مستقل است؛ adapter SQL
v2 فعلاً catalog را در RAM نگه می‌دارد و deltaهای تراکنش را در WAL ثبت می‌کند. این
مرزبندی از ادعای نادرستِ «SQL روی pager» جلوگیری می‌کند و مسیر اتصال SQL به pager
را برای milestone بعدی نگه می‌دارد.

## cursor، batch و SIMD

`src/query` ستون‌های typed، null bitmap، bufferهای variable-width، selection vector،
ordinal و budget مشترک دارد. هر batch حداکثر ۱۰۲۴ ردیف و سقف bytes تنظیم‌شده دارد.
cursor خطا را lazy اما terminal نگه می‌دارد؛ preflight نام ستون، پارامتر، WHERE و
projection حتی روی ورودی خالی انجام می‌شود. `LIMIT 0` خطای دیررس projection را حذف
نمی‌کند. SQL bounded فعلاً single-table و primitive scalar است و join/order/group/
distinct/function/cast/parameterهای این مسیر را صریحاً رد می‌کند؛ API collecting
قدیمی پوشش کامل خودش را حفظ می‌کند.

`experimental/rusql-accelerated` فقط post-filterهای infallible را در waveهای bounded
Rayon اجرا می‌کند؛ scan دیسک و ارزیابی fallible موازی نشده‌اند. comparison integer
با dispatch runtime به AVX-512 یا scalar می‌رود و null/tail/overflow را قبل از خروجی
mask کنترل می‌کند. benchmark موجود نشان می‌دهد wave همیشه سریع‌تر نیست؛ مسیر scalar
مرجع پیش‌فرض باقی می‌ماند.

## BwTree، io_uring و replication

`experimental/rusql-bwtree` یک index delta/base با directory immutable و CAS در سطح
directory است. split، consolidation و epoch reclamation آزمایش شده‌اند. `DurableIndex`
برای کلید/مقدارهای `Vec<u8>`، batch اتمیک، replay از checkpoint+WAL، receipt و fencing
در برابر outcome نامعلوم اضافه شده است؛ اما هنوز per-slot mapping CAS نسخهٔ اصلی
Bw-Tree، MVCC، یا SQL integration نیست و publication batch آن O(n) است.

`experimental/rusql-uring` backend اختیاری io_uring را با buffer مالکیت‌دار، generation
برای CQE و fallback قبل از اولین write فراهم می‌کند. تست native اجباری روی این host
واقعاً با `Selection::Uring` اجرا شده است. direct I/O برای WAL عمداً رد می‌شود چون frame
ها و checkpoint header طول و alignment ثابت ندارند. API مستقل `DirectPageFile` نیز
فقط Linux/RequireUring است، با `O_DIRECT` واقعی، قفل sidecar مشترک، صفحهٔ ۴ KiB و
آزمون اجباری میزبان. این API به WAL، checkpoint، PagedMap یا SQL متصل نیست و نباید با
handleهای buffered برای همان فایل استفاده شود.

`experimental/rusql-replication` قرارداد محدود row-register دارد: HLC، incarnation،
global RowId، tombstone، schema hash، bounded history/gap، contiguous ACK، rejection
frontier و resnapshot. `SqlReplica` یک projection واقعی در جدول `(identity TEXT
PRIMARY KEY, payload BLOB NOT NULL)` می‌سازد و outbox/inbox/rows را در همان commit v2
ثبت می‌کند. شبکه، احراز هویت، membership coordinator، PK دلخواه، secondary UNIQUE،
FK، CHECK و offline DDL خارج از این profile هستند.

## CLI و migration

برای فرمت جدید binary مستقل ساخته شده است:

```sh
cargo run --bin rusql-v2 -- app.rusql -e "SELECT * FROM users"
cargo run --bin rusql-v2 -- --atomic -f migration.sql app.rusql
cargo run --bin rusql-v2 -- new.rusql --import-legacy old.db --checkpoint
cargo run --bin rusql-v2 -- new.rusql --export-legacy restored.db
```

مهاجرت مقصد را exclusive و بدون جایگزینی فایل موجود می‌سازد؛ source دست‌نخورده
می‌ماند. export نیز publication بدون replace را رعایت می‌کند. shell قدیمی با
`rusql` باقی است و این ابزار فقط script/maintenance v2 را اجرا می‌کند.

## مدل‌سازی و شواهد

مدل‌های bounded در `models/` برای atomic publication تراکنش، ترتیب checkpoint و
CAS directory نوشته شده‌اند. اجرای TLC با `TLA2TOOLS_JAR=... python3 models/check.py`
هر سه مدل را بدون خطا بررسی کرده است؛ این مدل‌ها proof حافظهٔ Rust، unsafe pointer،
دستگاه واقعی یا liveness نامحدود نیستند.

آزمون‌های Linux فعلی شامل suite هسته، CLI، v2 engine/durability، ۴۰ سناریوی kill
واقعی برای WAL/checkpoint/pager، fault injectionهای short/zero/sync/rename، تست native
io_uring و O_DIRECT، ۶ آزمون BwTree، ۱۶ آزمون replication و ۱۲ آزمون accelerated است. پیش از
ادعای release باید matrix واقعی macOS/Windows، سخت‌افزارهای بدون AVX-512، native
cancel/error io_uring، benchmark دستگاهی و اتصال SQL به pager جداگانه تکمیل شود.
