from board_layouts import BoardLayout  # A library the scan does not read, which may add peer_ids.

from odoo import fields, models


class ModifierJob(models.Model):
    _name = "modifier.job"
    _description = "Modifier job"

    name = fields.Char()
    state = fields.Char()
    note = fields.Char()
    user_id = fields.Many2one("res.users")
    start = fields.Date()
    step_ids = fields.One2many("modifier.step", "job_id")
    lead_id = fields.Many2one("modifier.step")


class ModifierStep(models.Model):
    _name = "modifier.step"
    _description = "Modifier step"

    name = fields.Char()
    phase = fields.Char()
    remark = fields.Char()
    start = fields.Date()
    finish = fields.Date()
    job_id = fields.Many2one("modifier.job")
    peer_ids = fields.Many2many("modifier.job")
    lead_id = fields.Many2one("modifier.job")


class ModifierBoard(BoardLayout, models.Model):
    _name = "modifier.board"
    _description = "Modifier board"

    name = fields.Char()
    step_ids = fields.Many2many("modifier.step")
