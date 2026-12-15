from openerp import fields as fields2
from openerp import models
from openerp.osv import fields, orm, osv


class Labelled(object):
    def labels(self):
        return [record.name for record in self]


class Legacy9Register(models.BaseModel):
    _name = "legacy9.register"

    _columns = {"name": fields.char("Name")}


# BaseModel is a regular model until 9.saas~10, so 9.0 warns that this one has no access rule.
class Legacy9Tally(orm.BaseModel):
    _name = "legacy9.tally"

    _columns = {"name": fields.char("Name")}


class Legacy9Stamp(osv.osv, Labelled):
    _name = "legacy9.stamp"

    _columns = {"name": fields.char("Name")}


class Legacy9Entry(models.Model):
    _name = "legacy9.entry"

    ledger_id = fields2.Many2one("legacy9.ledger")
    register_id = fields2.Many2one("legacy9.register")
    tally_id = fields2.Many2one("legacy9.tally")
    stamp_id = fields2.Many2one("legacy9.stamp")


class Legacy9Ask(models.TransientModel):
    _name = "legacy9.ask"

    prompt_id = fields2.Many2one("legacy9.prompt")


class Helpers(models.BaseModel):
    _register = False


class Legacy9Wizard(Helpers, models.TransientModel):
    _name = "legacy9.wizard"


class Legacy9Shared(Helpers, models.AbstractModel):
    _name = "legacy9.shared"
