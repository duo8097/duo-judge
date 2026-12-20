# Sắp xếp dãy số

Cho một dãy gồm $n$ số nguyên. Hãy sắp xếp dãy theo thứ tự **tăng dần** và in kết quả.

## Input

- Dòng đầu tiên là số nguyên $n$ ($1 \le n \le 2 \cdot 10^5$).
- Dòng thứ hai gồm $n$ số nguyên $a_i$ ($-10^9 \le a_i \le 10^9$).

## Output

In ra $n$ số nguyên đã sắp xếp tăng dần, cách nhau bởi một khoảng trắng.

## Ví dụ

| Input | Output |
| --- | --- |
| `5`<br>`3 1 4 1 5` | `1 1 3 4 5` |
| `3`<br>`-2 10 0` | `-2 0 10` |

## Gợi ý

Có thể dùng `std::sort(a, a + n)` hoặc `std::sort(a.begin(), a.end())` với `std::vector`.
