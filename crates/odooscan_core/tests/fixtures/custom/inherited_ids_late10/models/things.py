from odoo import fields, models


class TagMixin(models.AbstractModel):
    _inherit = "inherited.b10.tag"

    note = fields.Char()
    tag = fields.Char()


class Delegate(models.Model):
    _inherit = "inherited.b10.delegate"

    ribbon = fields.Char()
