from openerp import fields, models


class TagMixin(models.AbstractModel):
    _inherit = "inherited.b9.tag"

    note = fields.Char()
    tag = fields.Char()


class Delegate(models.Model):
    _inherit = "inherited.b9.delegate"

    ribbon = fields.Char()


class Forwarded(models.Model):
    _inherit = "inherited.b9.forwarded"
