from odoo import fields, models


class Mw17Shelf(models.Model):
    _name = "mw17.shelf"
    _description = "Shelf"

    name = fields.Char()
    sequence = fields.Integer()
    box_definition = fields.PropertiesDefinition("Box properties")


class Mw17Box(models.Model):
    _name = "mw17.box"
    _description = "Box"

    name = fields.Char()
    shelf_id = fields.Many2one("mw17.shelf")
    details = fields.Properties("Details", definition="shelf_id.box_definition")
