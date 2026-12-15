from odoo import fields, models


class TagMixin(models.AbstractModel):
    _inherit = "inherited.b13.tag"

    side = fields.Char()
