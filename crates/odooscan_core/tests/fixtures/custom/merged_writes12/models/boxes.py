from odoo import fields, models


class Mw12Tag(models.Model):
    _name = "mw12.tag"
    _description = "Tag"

    name = fields.Char()


class Mw12Box(models.Model):
    _name = "mw12.box"
    _description = "Box"

    name = fields.Char()
    tag_ids = fields.Many2many("mw12.tag")
    line_ids = fields.One2many("mw12.line", "box_id")


class Mw12Line(models.Model):
    _name = "mw12.line"
    _description = "Box line"

    name = fields.Char()
    box_id = fields.Many2one("mw12.box")
