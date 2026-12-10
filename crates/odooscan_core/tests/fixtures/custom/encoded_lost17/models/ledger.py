from odoo import fields, models


class Ledger(models.Model):
    _name = "lost17.ledger"
    _description = "Ledger"

    code = fields.Char()
    state = fields.Char()
