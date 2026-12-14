from odoo import fields, models


class MwShelf(models.Model):
    _name = "mw.shelf"
    _description = "Shelf"

    name = fields.Char()
    sequence = fields.Integer()
    box_definition = fields.PropertiesDefinition("Box properties")


class MwTag(models.Model):
    _name = "mw.tag"
    _description = "Tag"

    name = fields.Char()


class MwBox(models.Model):
    _name = "mw.box"
    _description = "Box"

    name = fields.Char()
    shelf_id = fields.Many2one("mw.shelf")
    tag_ids = fields.Many2many("mw.tag")
    line_ids = fields.One2many("mw.line", "box_id")
    details = fields.Properties("Details", definition="shelf_id.box_definition")


class MwLine(models.Model):
    _name = "mw.line"
    _description = "Box line"

    name = fields.Char()
    note = fields.Char()
    box_id = fields.Many2one("mw.box")
    tag_id = fields.Many2one("mw.tag")
    part_ids = fields.One2many("mw.part", "line_id")


class MwPart(models.Model):
    _name = "mw.part"
    _description = "Line part"

    name = fields.Char()
    line_id = fields.Many2one("mw.line")
