import unittest
from booking import free_slots


class T(unittest.TestCase):
    def test_simple(self):
        self.assertEqual(free_slots([(600, 660)], 540, 720, 30), [(540, 600), (660, 720)])
