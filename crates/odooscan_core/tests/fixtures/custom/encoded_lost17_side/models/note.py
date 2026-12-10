from odoo import fields, models


class Note(models.Model):
    _name = "lost17.note"
    _description = "Note"

    name = fields.Char()
    code = fields.Char()
    state = fields.Char()
    ledger_ids = fields.Many2many("lost17.ledger")
