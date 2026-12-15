from odoo import fields, models


class LentRoom(models.Model):
    _name = "lent.room"
    _description = "Room with a row in the lent file"


class LentDesk(models.Model):
    _name = "lent.desk"
    _description = "Desk with a row in the lent file"


class LentChair(models.Model):
    _name = "lent.chair"
    _description = "Chair with a row in the lent file"


class LentLamp(models.Model):
    _name = "lent.lamp"
    _description = "Lamp open to all in the lent file"


class LentShelf(models.Model):
    _name = "lent.shelf"
    _description = "Shelf with a row in the copy nothing loads"


class LentPlate(models.Model):
    _name = "lent.plate"
    _description = "Plate"

    code = fields.Char(required=True)


class LentBadge(models.Model):
    _name = "lent.badge"
    _description = "Badge"
    _inherits = {"lent.plate": "plate_id"}

    plate_id = fields.Many2one("lent.plate", required=True, ondelete="cascade")


class LentTag(models.Model):
    _name = "lent.tag"
    _description = "Tag"

    plate_id = fields.Many2one("lent.plate")
