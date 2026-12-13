from odoo import fields, models


class PlaceKind(models.Model):
    _name = "place.kind"
    _description = "Place kind"

    name = fields.Char()


class PlaceLineKind(models.Model):
    _name = "place.line.kind"
    _description = "Place line kind"

    name = fields.Char()
    rate = fields.Float()

    def action_weigh(self):
        return True


class PlaceLine(models.Model):
    _name = "place.line"
    _description = "Place line"

    name = fields.Char()
    qty = fields.Float()
    kind_id = fields.Many2one("place.line.kind")


class PlaceOrder(models.Model):
    _name = "place.order"
    _description = "Place order"

    name = fields.Char()
    kind_id = fields.Many2one("place.kind")
    line_ids = fields.Many2many("place.line")


class PlaceBill(models.Model):
    _name = "place.bill"
    _description = "Place bill"

    name = fields.Char()
    kind_id = fields.Many2one("place.kind")
    line_ids = fields.Many2many("place.line")


class PlaceVisit(models.Model):
    _name = "place.visit"
    _description = "Place visit"

    name = fields.Char()
    kind_id = fields.Many2one("place.kind")
    line_ids = fields.Many2many("place.line")


class PlaceMixin(models.AbstractModel):
    _name = "place.mixin"
    _description = "Place mixin"


class PlaceTour(models.Model):
    _name = "place.tour"
    _inherit = ["place.mixin"]
    _description = "Place tour"

    name = fields.Char()
    kind_id = fields.Many2one("place.kind")
    line_ids = fields.Many2many("place.line")


class PlacePermit(models.Model):
    _name = "place.permit"
    _description = "Place permit"
    _inherits = {"place.order": "order_id"}

    order_id = fields.Many2one("place.order", required=True, ondelete="cascade")

    def _x_unknown(self):
        self.env.cr.execute("SELECT p.x_unknown FROM place_permit p")
