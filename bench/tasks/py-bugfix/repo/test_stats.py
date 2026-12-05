import unittest
from stats import mean, median, variance, percentile


class T(unittest.TestCase):
    def test_mean(self):
        self.assertEqual(mean([1, 2, 3]), 2)

    def test_mean_empty(self):
        with self.assertRaises(ValueError):
            mean([])

    def test_median(self):
        self.assertEqual(median([3, 1, 2]), 2)
        self.assertEqual(median([4, 1, 3, 2]), 2.5)

    def test_variance(self):
        self.assertAlmostEqual(variance([2, 4, 4, 4, 5, 5, 7, 9], sample=False), 4.0)
        self.assertAlmostEqual(variance([1, 2, 3, 4]), 1.6666666, places=5)

    def test_percentile(self):
        self.assertEqual(percentile([15, 20, 35, 40, 50], 100), 50)
        self.assertEqual(percentile([15, 20, 35, 40, 50], 40), 20)
