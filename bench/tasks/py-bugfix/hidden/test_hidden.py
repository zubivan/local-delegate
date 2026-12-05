import unittest
from stats import mean, median, percentile


class H(unittest.TestCase):
    def test_more(self):
        self.assertEqual(mean([5]), 5)
        self.assertEqual(median([7]), 7)
        self.assertEqual(percentile([1, 2, 3, 4], 0), 1)
        self.assertEqual(percentile([1, 2, 3, 4], 50), 2)
        with self.assertRaises(ValueError):
            median([])
