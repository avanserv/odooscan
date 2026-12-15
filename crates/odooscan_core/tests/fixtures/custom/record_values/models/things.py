from odoo import _, fields, models, release, tools
from odoo.addons.base.models.image_mixin import ImageMixin

KW = {"readonly": True}
LABELS = {"a": "Named elsewhere"}
STATES = [("a", "Ay")]
OTHER_MODEL = "rv." + "other"
INVERSE = "thing" + "_id"
TABLE = "rv_" + "computed"


class RvOther(models.Model):
    _name = "rv.other"
    _description = "Other"

    name = fields.Char()
    code = fields.Selection([("c", "Cee"), ("d", "Dee")])


class RvShared(models.Model):
    _name = "rv.shared"
    _description = "Shared"
    _table = "rv_other"

    name = fields.Char()


class RvComputed(models.Model):
    _name = "rv.computed"
    _description = "Computed table"
    _table = TABLE

    name = fields.Char()


class RvComputedTwin(models.Model):
    _name = "rv.computed.twin"
    _description = "Same table as rv.computed"
    _table = "rv_computed"

    name = fields.Char()


class RvBlended(ImageMixin, models.Model):
    _name = "rv.blended"
    _description = "Blended"

    other_id = fields.Many2one("rv.other")
    state = fields.Selection([("a", "Ay")])


class RvBlendedHeir(models.Model):
    _name = "rv.blended.heir"
    _inherit = "rv.blended"
    _description = "Blended heir"


class RvAction(models.Model):
    _name = "rv.action"
    _description = "Action"

    name = fields.Char()


class RvActionWindow(models.Model):
    _name = "rv.action.window"
    _inherit = "rv.action"
    _description = "Window action"

    extra = fields.Char()


class RvParent(models.Model):
    _name = "rv.parent"
    _description = "Parent"

    name = fields.Char()
    kind = fields.Selection([("x", "Ex"), ("y", "Why")])
    twin_id = fields.Many2one("rv.other")
    shade_id = fields.Many2one("rv.other")


class RvChild(models.Model):
    _name = "rv.child"
    _description = "Child"
    _inherits = {"rv.parent": "parent_id"}

    parent_id = fields.Many2one("rv.parent", required=True, ondelete="cascade")
    shade_id = fields.Many2one("rv.parent")


class RvLine(models.Model):
    _name = "rv.line"
    _description = "Line"

    thing_id = fields.Many2one("rv.thing")
    other_id = fields.Many2one("rv.other")
    state = fields.Selection([("a", "Ay")])


class RvThing(models.Model):
    _name = "rv.thing"
    _description = "Thing"

    name = fields.Char()
    parent_id = fields.Many2one("rv.parent")
    other_id = fields.Many2one("rv.other")
    other_ids = fields.Many2many("rv.other", string="Others")
    line_ids = fields.One2many("rv.line", "thing_id")
    loose_line_ids = fields.One2many("rv.line", INVERSE)
    action_id = fields.Many2one("rv.action")
    target_named = fields.Reference([("rv.other", "Other")], comodel_name="rv.other")
    res_named_id = fields.Many2oneReference(model_field="res_model", comodel_name="rv.other")
    res_model = fields.Char()
    count_named = fields.Integer(comodel_name="rv.other")
    related_other_id = fields.Many2one(related="parent_id.twin_id", store=True)
    computed_other_id = fields.Many2one("rv.other", compute="_compute_other_id")
    named_id = fields.Many2one(comodel_name=OTHER_MODEL)
    spread_id = fields.Many2one("rv.other", **KW)
    spread_bare_id = fields.Many2one(store=True, **KW)
    side_id = fields.Many2one("rv.side.only")
    retyped_id = fields.Many2one("rv.other")
    fallen_id = fields.Many2one("rv.other")
    computed_id = fields.Many2one("rv.computed")
    blended_id = fields.Many2one("rv.blended")
    blended_heir_id = fields.Many2one("rv.blended.heir")
    state = fields.Selection([("a", "Ay"), ("b", _("Bee"))])
    rated = fields.Selection([("a", LABELS["a"])])
    by_method = fields.Selection("_list_kinds")
    by_lambda = fields.Selection(lambda self: self._list_kinds())
    by_variable = fields.Selection(STATES)
    by_int = fields.Selection([(1, "One")])
    by_tuple = fields.Selection((("a", "Ay"), ("b", "Bee")))
    unchecked = fields.Selection([("a", "Ay")], validate=False)
    related_kind = fields.Selection([("a", "Ay")], related="parent_id.kind", store=True)
    computed_kind = fields.Selection([("a", "Ay")], compute="_compute_kind")
    lone = fields.Selection(selection_add=[("a", "Ay")])
    added = fields.Selection([("a", "Ay")])
    spread_kind = fields.Selection([("a", "Ay")])

    def _compute_other_id(self):
        self.computed_other_id = False

    def _compute_kind(self):
        self.computed_kind = "a"

    def _list_kinds(self):
        return STATES


class RvThingByCompany(models.Model):
    _inherit = "rv.thing"

    agent_id = fields.Many2one("res.partner", company_dependent=True)
    grade = fields.Selection([("gold", "Gold"), ("silver", "Silver")], company_dependent=True)
    unstored_agent_id = fields.Many2one("res.partner", company_dependent=True, store=False)
    unstored_grade = fields.Selection([("gold", "Gold")], company_dependent=True, store=False)
    computed_agent_id = fields.Many2one("res.partner", company_dependent=True, compute="_compute_agent_id")
    computed_grade = fields.Selection([("gold", "Gold")], company_dependent=True, compute="_compute_grade")

    def _compute_agent_id(self):
        self.computed_agent_id = False

    def _compute_grade(self):
        self.computed_grade = "gold"


class RvStamped(models.Model):
    _name = "rv.stamped"
    _description = "Holds the fields a Python base gives"

    other_id = fields.Many2one("rv.other")
    state = fields.Selection([("a", "Ay")])


class RvChained(RvStamped):
    _name = "rv.chained"
    _inherit = ["rv.stamped"]
    _description = "Python base that _inherit reads too"


# BaseModel is AbstractModel from 9.saas~10, so Odoo asks no access rule of it. PostgreSQL writes a
# record of so plain a view to its table.
class RvReport(models.BaseModel):
    _name = "rv.report"
    _description = "Report"
    _auto = False

    id = fields.Id()
    name = fields.Char()

    def init(self):
        tools.drop_view_if_exists(self.env.cr, "rv_report")
        self.env.cr.execute("CREATE VIEW rv_report AS (SELECT id, name FROM rv_other)")


class RvBranched(models.Model):
    _name = "rv.branched"
    _description = "Table set under an if"

    if release.version_info >= (18, 0):
        _table = "rv_other"

    name = fields.Char()


class RvTried(models.Model):
    _name = "rv.tried"
    _description = "Table set under a try"

    try:
        _table = tools.config["rv_table"]
    except KeyError:
        _table = "rv_other"

    name = fields.Char()


class RvUnpacked(models.Model):
    _name = "rv.unpacked"
    _description = "Table unpacked"
    _table, _order = "rv_other", "name"

    name = fields.Char()


class RvSettled(models.Model):
    _name = "rv.settled"
    _description = "Table set plainly after an if"

    if release.version_info >= (18, 0):
        _table = "rv_other"
    _table = "rv_settled"

    name = fields.Char()


class RvThingByTable(models.Model):
    _inherit = "rv.thing"

    report_id = fields.Many2one("rv.report")
    branched_id = fields.Many2one("rv.branched")
    settled_id = fields.Many2one("rv.settled")
