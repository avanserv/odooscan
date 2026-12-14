from odoo import fields, models


class TagMixin(models.AbstractModel):
    _inherit = "inherited.b13.tag"

    note = fields.Char()
    tag = fields.Char()


class Delegate(models.Model):
    _inherit = "inherited.b13.delegate"

    ribbon = fields.Char()
