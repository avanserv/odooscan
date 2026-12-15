from odoo import fields, models, release


class RackAway(models.Model):
    _inherit = "ghost.rack"

    stock = fields.Integer()
    shelf = fields.Char()
    name = fields.Char()

    def stock_field(self):
        self.env.ref("field_ids_away.field_rack_table_stock")
        self.env.ref("field_ids_away.field_rack_table_tally")


class OldAway(models.Model):
    _inherit = "field.ids.old"

    tally = fields.Integer()


PALLETS = "pallet" + "_table"


class PalletAway(models.Model):
    _inherit = "ghost.pallet"
    _table = PALLETS

    weight = fields.Integer()


class StandAway(models.Model):
    _inherit = "ghost.stand"

    if release.version_info >= (10, 0):
        _table = "stand_table"

    depth = fields.Integer()


class BerthAway(models.Model):
    _inherit = "ghost.berth"

    length = fields.Integer()
