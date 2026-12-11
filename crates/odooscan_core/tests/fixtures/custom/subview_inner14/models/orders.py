from odoo import fields, models


class SiOrder(models.Model):
    _name = "si.order"
    _description = "Inner replace order"

    name = fields.Char()
    plain_ids = fields.One2many("si.plain", "order_id")


class SiPlain(models.Model):
    _name = "si.plain"
    _description = "Inner replace line"

    order_id = fields.Many2one("si.order")
    weight = fields.Float()
