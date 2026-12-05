import unittest
import shop
from shop.users import get_usr, get_usr_name
from shop.orders import order_owner


class T(unittest.TestCase):
    def test_get(self):
        self.assertEqual(get_usr(1)["name"], "ada")
        self.assertEqual(shop.get_usr(2)["name"], "bob")
        self.assertEqual(get_usr_name(3), None)
        self.assertEqual(order_owner({"customer": 2}), "bob")
