from odoo import fields, models


class ModifierBrook(models.Model):
    _name = "modifier.brook"
    _description = "Modifier brook"

    name = fields.Char()
    note = fields.Char()
    depth = fields.Integer()
    level = fields.Integer()
    shore_id = fields.Many2one("res.users")


class ModifierFen(models.Model):
    _name = "modifier.fen"
    _description = "Modifier fen"

    name = fields.Char()
    note = fields.Char()
