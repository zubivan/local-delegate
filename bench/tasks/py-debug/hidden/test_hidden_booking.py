import unittest
from booking import merge, free_slots


class H(unittest.TestCase):
    def test_merge(self):
        self.assertEqual(merge([(5, 8), (1, 3), (3, 4)]), [(1, 4), (5, 8)])
        self.assertEqual(merge([(1, 10), (2, 3), (4, 5)]), [(1, 10)])
        self.assertEqual(merge([]), [])

    def test_free(self):
        self.assertEqual(free_slots([(600, 700), (620, 640)], 540, 720, 20), [(540, 600), (700, 720)])
        self.assertEqual(free_slots([(660, 690), (600, 630)], 540, 720, 30), [(540, 600), (630, 660), (690, 720)])
        self.assertEqual(free_slots([(500, 560)], 540, 600, 10), [(560, 600)])
        self.assertEqual(free_slots([(600, 610)], 540, 720, 60), [(540, 600), (610, 720)])
        self.assertEqual(free_slots([(700, 800)], 540, 720, 10), [(540, 700)])
        self.assertEqual(free_slots([], 540, 720, 200), [])
