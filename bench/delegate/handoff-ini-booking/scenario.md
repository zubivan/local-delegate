You are the supervising engineer in a coding session on this repository (a small, stdlib-only Python 3 project,
tests run with `python3 -m unittest -q`). Your session's context budget is nearly exhausted, so you must hand
the remaining work to a local worker model that has NOT seen this conversation.

What happened in the session so far:
- The user asked for two things: (1) implement `parse_ini` in ini.py exactly as its docstring specifies, with
  unittest tests in a new test_ini.py; (2) fix a bug report about booking.py: "Free-slot search sometimes offers
  a slot that overlaps an existing booking, and sometimes misses a free slot entirely. It seems to happen when
  bookings touch end-to-start, when bookings are given out of order, or when one booking is entirely inside
  another." Regression tests for it belong in test_booking.py.
- You read both files (below) but have not changed anything yet.
- In booking.py you suspect `merge` (it assumes sorted input, uses `<` instead of `<=` for touching intervals,
  and overwrites the end instead of taking the max) and the `>` vs `>=` length comparison in `free_slots`;
  bookings that start before day_start or end after day_end also look suspicious.
- The user wants the public APIs and documented semantics unchanged.
