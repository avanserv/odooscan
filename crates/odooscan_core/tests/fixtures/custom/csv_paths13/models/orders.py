from odoo import fields, models


class Cp13Order(models.Model):
    _name = "cp13.order"
    _description = "Order"

    name = fields.Char()
    line_ids = fields.One2many("cp13.line", "order_id")


class Cp13Line(models.Model):
    _name = "cp13.line"
    _description = "Order line"

    name = fields.Char()
    order_id = fields.Many2one("cp13.order")
