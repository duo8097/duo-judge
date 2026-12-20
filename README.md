# Duo Judge

Một Online Judge nhỏ chạy hoàn toàn trên máy của bạn. Backend viết bằng Rust
(axum + tokio), frontend là một file HTML/JS thuần do chính server phục vụ.
Máy không cần cài C++ compiler: server dùng `zig c++` và tự tải Zig khi cần.

> [!WARNING]
> **KHÔNG SANDBOX.** Code C++ được biên dịch và chạy trực tiếp trên máy với
> quyền của user đang chạy server. Nó có thể đọc/ghi file, mở mạng, hoặc chạy
> chương trình khác. Chỉ nộp code do chính bạn viết/kiểm tra.
>
> Server **luôn bind `127.0.0.1`** và không có tùy chọn mở ra mạng LAN.

## Tính năng

- Quét bài trong `problems/`, có endpoint reload.
- Tự tìm Zig theo thứ tự: `PATH` → `./tools/zig/` → tải bản stable mới nhất.
- Tải Zig từ `https://ziglang.org/download/index.json`, kiểm tra SHA-256,
  giải nén vào `./tools/zig/` và tái sử dụng ở các lần chạy sau.
- Biên dịch C++17 với `zig c++ -O2 -std=c++17`.
- Chấm tuần tự từng bài nộp (semaphore 1) để thời gian đo ổn định.
- Verdict: `AC`, `WA`, `TLE`, `RE`, `CE`; kèm thời gian từng test.
- Giới hạn output, giới hạn thời gian chạy và thời gian biên dịch.
- Frontend: chọn bài, render Markdown cơ bản, editor hỗ trợ Tab, bảng kết quả
  theo màu verdict, trạng thái toolchain, dark mode theo `prefers-color-scheme`.

## Yêu cầu

- **Khi chạy bản có sẵn:** không cần Rust. Bản Windows x86_64 đã build sẵn ở
  `bin/duo-judge.exe`; dùng `run.cmd`.
- **Khi tự build:** Rust + Cargo (edition 2021).
- Windows hoặc Linux (toolchain Zig cũng hỗ trợ macOS, nhưng memory limit
  trên macOS chưa được triển khai).
- Internet ở lần chạy đầu tiên nếu máy chưa có Zig trong `PATH` và chưa có
  `tools/zig/`.

## Chạy không cần Rust (Windows)

Nhấp đúp `run.cmd`, hoặc:

```powershell
.\run.cmd
```

Đổi cổng:

```powershell
.\run.cmd 8080
```

Launcher chạy `bin\duo-judge.exe` với thư mục làm việc là thư mục project, nên
`problems/` và `tools/zig/` (nếu có) được dùng đúng chỗ. Bản `.exe` này là bản
Windows x86_64. Trên Linux, hãy build một lần rồi chạy
`./target/release/duo-judge`; sau đó không cần Rust nữa.

## Build và chạy từ source

```bash
cargo run --release
```

Mặc định server ở **http://127.0.0.1:3000**. Đổi cổng:

```bash
# Linux/macOS
PORT=8080 cargo run --release
```

```powershell
# Windows PowerShell
$env:PORT = "8080"
cargo run --release
```

Lần đầu chạy, console sẽ in tiến trình tải Zig (khoảng 100 MB), kiểm tra
checksum và giải nén. Các lần sau toolchain được dùng lại ngay.

Chạy unit test:

```bash
cargo test
```

## Thêm bài tập

Mỗi bài là một thư mục trong `problems/`:

```text
problems/
  my-problem/
    problem.json
    statement.md
    tests/
      1.in
      1.out
      2.in
      2.out
```

`problem.json`:

```json
{
  "title": "Tên bài",
  "time_limit_ms": 1000,
  "memory_limit_mb": 256,
  "stop_on_first_failure": true
}
```

- `time_limit_ms`, `memory_limit_mb`: bắt buộc, phải lớn hơn 0.
- `stop_on_first_failure`: tùy chọn, mặc định `true`. Nếu `false`, server vẫn
  chấm các test tiếp theo sau khi có test sai. Verdict tổng luôn là verdict xấu
  đầu tiên theo thứ tự test.
- Test được ghép theo tên số: `1.in` ↔ `1.out`. Tên test phải là số, có ít nhất
  một cặp test.
- `statement.md` là tùy chọn; thiếu file thì frontend hiện thông báo.

Sau khi thêm/sửa bài, reload mà không cần khởi động lại server:

```bash
curl -X POST http://127.0.0.1:3000/api/problems/reload
```

Hoặc PowerShell:

```powershell
Invoke-RestMethod -Method Post http://127.0.0.1:3000/api/problems/reload
```

## API

| Method | Path | Mô tả |
| --- | --- | --- |
| `GET` | `/` | Frontend |
| `GET` | `/api/status` | Trạng thái toolchain Zig |
| `GET` | `/api/problems` | Danh sách bài |
| `GET` | `/api/problems/{id}` | Đề bài + giới hạn |
| `POST` | `/api/problems/reload` | Quét lại thư mục `problems/` |
| `POST` | `/api/submit` | Nộp và chấm bài |

Nộp bài:

```json
POST /api/submit
{ "problem_id": "a-plus-b", "code": "#include <iostream>\nint main(){}" }
```

Kết quả:

```json
{
  "verdict": "WA",
  "tests": [
    { "test": 1, "verdict": "WA", "time_ms": 22, "message": "Output không khớp đáp án" }
  ]
}
```

Với lỗi biên dịch, `verdict` là `CE`, `compile_message` chứa stderr (tối đa
khoảng 10 KB) và `tests` rỗng.

## Cách chấm

1. Tạo thư mục tạm bằng `tempfile`, ghi `sol.cpp`.
2. Biên dịch bằng Zig với timeout **90 giây**. Cache Zig dùng chung ở
   `tools/zig-cache` để lần biên dịch sau nhanh hơn.
3. Với từng test (tuần tự): spawn executable, pipe stdin/stdout, bỏ stderr,
   `kill_on_drop(true)`.
4. Ghi input ở task riêng; đọc stdout tối đa **16 MB**. Vượt giới hạn →
   `RE` kèm lý do.
5. Bọc toàn bộ bằng timeout theo `time_limit_ms` → `TLE`.
6. Exit code khác 0 hoặc process bị kill bởi signal → `RE`.
7. So sánh output theo token (`split_whitespace`), nên khác khoảng trắng /
   xuống dòng cuối không ảnh hưởng kết quả → `AC`/`WA`.

### Memory limit

| Nền tảng | Cách làm |
| --- | --- |
| Linux | `setrlimit(RLIMIT_AS)` trong `pre_exec` của process con |
| Windows | Job Object với `JOB_OBJECT_LIMIT_PROCESS_MEMORY` + `KILL_ON_JOB_CLOSE` |
| macOS | Chưa áp dụng memory limit |

Windows Job Object được gắn **ngay sau khi spawn**, nên có một khoảng race rất
ngắn trước khi limit có hiệu lực. Đây không phải một sandbox bảo mật.

## Cấu trúc project

```text
src/
  main.rs       # khởi động server, bind loopback
  api.rs        # route HTTP, trạng thái chia sẻ
  problems.rs   # quét và parse problems/
  toolchain.rs  # tìm/tải/kiểm tra/giải nén Zig
  judge.rs      # compile, chạy test, giới hạn, so output
web/
  index.html    # frontend một file (include_str!)
problems/
  a-plus-b/
  sort-numbers/
bin/
  duo-judge.exe # bản Windows build sẵn
run.cmd         # launcher không cần Rust
tools/          # Zig tải về, nằm trong .gitignore
```

## Giới hạn đã biết

- **Không sandbox** và không cô lập file system/network. Đây là công cụ cho
  code của chính bạn, không phải dịch vụ chấm code công khai.
- Chỉ chấm một bài nộp tại một thời điểm; request nộp bài phải chờ bài trước.
- Không có lịch sử nộp bài, tài khoản hay cơ sở dữ liệu.
- So sánh token đơn giản: không có checker đặc biệt, không có sai số cho số thực.
- Stderr của chương trình bị bỏ; chỉ exit code/quá thời gian/quá output được báo.
- Giới hạn bộ nhớ trên Windows là best-effort do race lúc gắn Job Object.
- Lần biên dịch đầu tiên có thể chậm vì Zig xây cache C++ runtime; timeout biên
  dịch là 90 giây.
- Toolchain Zig tải từ Internet ở lần đầu; nếu có lỗi mạng, server vẫn chạy
  nhưng nộp bài sẽ trả lỗi cho đến khi toolchain sẵn sàng.
