from odoo import fields, models


class TagMixin(models.AbstractModel):
    _inherit = "inherited.b14.tag"

    note = fields.Char()
    tag = fields.Char()


class Delegate(models.Model):
    _inherit = "inherited.b14.delegate"

    ribbon = fields.Char()
