"""Find free slots in a day given existing bookings.

Times are integer minutes since midnight. Intervals are half-open [start, end).
"""


def merge(bookings):
    """Merge overlapping or touching bookings into disjoint sorted intervals."""
    out = []
    for s, e in bookings:
        if out and s < out[-1][1]:
            out[-1] = (out[-1][0], e)
        else:
            out.append((s, e))
    return out


def free_slots(bookings, day_start, day_end, min_len):
    """Return free [start, end) gaps within [day_start, day_end) of at least min_len minutes."""
    slots = []
    cur = day_start
    for s, e in merge(bookings):
        if s - cur > min_len:
            slots.append((cur, s))
        cur = e
    if day_end - cur >= min_len:
        slots.append((cur, day_end))
    return slots
