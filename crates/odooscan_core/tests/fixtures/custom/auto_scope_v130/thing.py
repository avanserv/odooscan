from odoo import fields, models


class AutoScopeThing(models.Model):
    _inherit = "auto.scope.thing"

    v130_shown_id = fields.Many2one("auto.scope.thing", domain="[('next_stamp', '=', 'a')]")
