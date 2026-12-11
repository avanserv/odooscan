from odoo import api, fields, models


class AnchorOrder(models.Model):
    _name = "anchor.order"
    _description = "Anchor order"

    name = fields.Char()
    qty = fields.Integer()
    line_ids = fields.One2many("anchor.line", "order_id")

    def action_confirm(self):
        return True

    def action_close(self):
        return True

    def action_hold(self):
        return True


class AnchorLine(models.Model):
    _name = "anchor.line"
    _description = "Anchor line"

    name = fields.Char()
    qty = fields.Integer()
    order_id = fields.Many2one("anchor.order")

    def action_split(self):
        return True

    def action_merge(self):
        return True

    def action_reset(self):
        return True

    @api.private
    def action_hold(self):
        return True
